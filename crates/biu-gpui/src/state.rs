use crate::image_loader::{fetch_render_image, CoverKey, CoverStore};
use crate::theme::BiuPalette;
use biu_audio::{
    AudioEngine, AudioEvent, AudioSource, MediaControlAction, MediaControlsBridge,
    MediaControlsConfig, PlayQueue, PlaybackSnapshot, PlaybackState, SPECTRUM_BARS,
};
use biu_core::auto_lyrics::{
    AutoLyrics, LyricsHint, format_lrc, run_auto_lyrics_with_hint, should_auto_align,
};
use biu_core::bili::BiliClient;
use biu_core::download::{DownloadFormat, DownloadManager};
use biu_core::image_cache::{ImageCache, ThumbSize};
use biu_core::lyrics::matcher::{
    SMART_MATCHER_VERSION, auto_match_lyrics, effective_search_title,
};
use biu_core::lyrics::{load_cached_lyrics, save_cached_lyrics, CachedLyrics, LyricsClient};
use biu_core::media_cache::{MediaCache, PreparedAudio};
use biu_core::range_stream::RemoteRangeSource;
use biu_core::store::Store;
use biu_core::updater::{
    UpdateChannel, UpdateCheckResult, UpdateInfo, UpdaterClient, install_and_relaunch,
};
use biu_core::{
    AppSettings, FavFolder, LyricsCandidate, LyricsData, MediaPage, PlayMode, TrackItem,
    TrackSource, UserInfo,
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

/// Shared background services (pure Rust, zero UI coupling).
pub struct Services {
    pub rt: tokio::runtime::Runtime,
    pub store: Store,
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
            && !settings.ffmpeg_path.trim().is_empty() {
                audio.set_ffmpeg_path(Some(PathBuf::from(settings.ffmpeg_path.trim())));
            }

        let (media_controls, media_control_rx) =
            MediaControlsBridge::new(MediaControlsConfig::default());

        Ok(Self {
            rt,
            store,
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
    pub auto_lyrics_running: bool,
    active_auto_lyrics_abort: Option<tokio::task::AbortHandle>,
    lyrics_match_outcome: Option<LyricsMatchOutcome>,
    pub current_video_pages: Vec<MediaPage>,
    pub current_audio_badge: Option<String>,
    pub current_track_liked: bool,
    pub resolve_request_id: u64,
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
                && let Ok(items) = serde_json::from_value::<Vec<TrackItem>>(items_val.clone()) {
                    let start = val.get("currentIndex").and_then(|v| v.as_u64()).map(|v| v as usize);
                    if !items.is_empty() {
                        queue.set_queue(items, start.unwrap_or(0));
                    }
                }
            if let Some(mode_val) = val.get("mode")
                && let Ok(mode) = serde_json::from_value::<PlayMode>(mode_val.clone()) {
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
            auto_lyrics_running: false,
            active_auto_lyrics_abort: None,
            lyrics_match_outcome: None,
            current_video_pages: Vec::new(),
            current_audio_badge: None,
            current_track_liked: false,
            resolve_request_id: 0,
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
        self.services.audio.set_waveform_enabled(self.is_full_screen);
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
        f(&mut self.settings);
        let _ = self.services.store.save_app_settings(&self.settings);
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
        self.notify_ui(cx);
    }

    pub fn push_search_history(&mut self, term: String) {
        self.search_history.retain(|s| s != &term);
        self.search_history.insert(0, term);
        self.search_history.truncate(20);
        let _ = self.services.store.write(
            "search-history",
            serde_json::json!({ "items": self.search_history }),
        );
    }

    pub fn remove_search_history(&mut self, term: &str, cx: &mut Context<Self>) {
        let before = self.search_history.len();
        self.search_history.retain(|s| s != term);
        if self.search_history.len() != before {
            let _ = self.services.store.write(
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
            .store
            .write("search-history", serde_json::json!({ "items": [] }));
        self.notify_ui(cx);
    }

    pub fn persist_queue(&self) {
        let val = serde_json::json!({
            "items": self.queue.items(),
            "currentIndex": self.queue.current_index(),
            "mode": self.queue.mode(),
        });
        let _ = self.services.store.write("play-queue", val);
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
        self.queue.play_or_insert(track.clone());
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

    fn cancel_active_auto_lyrics(&mut self) {
        if let Some(handle) = self.active_auto_lyrics_abort.take() {
            handle.abort();
        }
        self.auto_lyrics_running = false;
    }

    fn invalidate_active_playback(&mut self) {
        self.cancel_active_resolve();
        self.cancel_active_auto_lyrics();
        self.lyrics_match_outcome = None;
        self.resolve_request_id = self.resolve_request_id.wrapping_add(1);
        self.audio_generation = 0;
        self.services.audio.stop();
        if let Some(prev) = self.active_prepared.take() {
            prev.abort();
        }
        if let Some(prev_remote) = self.active_remote_range.take() {
            prev_remote.abort();
        }
        self.snapshot = self.services.audio.snapshot();
        self.current_track_audio_path = None;
        self.services.media_controls.set_stopped();
        self.last_mc_state = Some(PlaybackState::Stopped);
        self.lyrics = LyricsData::default();
        self.lyrics_offset_secs = 0.0;
        self.lyrics_loading = false;
        self.current_video_pages.clear();
        self.current_audio_badge = None;
        self.current_track_liked = false;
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
            UpdateState::Checking
                | UpdateState::Downloading { .. }
                | UpdateState::Installing(_)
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
        if let Some(track) = self.current_track()
            && !self.lyrics.lines.is_empty()
        {
            let (primary_key, _) = lyrics_cache_keys(track);
            let cached = lyrics_data_to_cached(&self.lyrics, self.lyrics_offset_secs * 1000.0, true);
            let _ = save_cached_lyrics(&self.services.store, &primary_key, &cached, true);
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
                            if target_like { "已点赞" } else { "已取消点赞" },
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
        if self.snapshot.state == PlaybackState::Idle
            && let Some(track) = self.queue.current().cloned()
        {
            self.start_playback_for_track(track, cx);
            return;
        }
        self.services.audio.toggle_play();
        self.snapshot = self.services.audio.snapshot();
        self.notify_ui(cx);
    }

    pub fn next_track(&mut self, auto_advance: bool, cx: &mut Context<Self>) {
        if let Some(track) = self.queue.next_track(auto_advance).cloned() {
            self.persist_queue();
            self.start_playback_for_track(track, cx);
        } else {
            self.services.audio.stop();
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
        self.snapshot = self.services.audio.snapshot();
        let playing = self.snapshot.state == PlaybackState::Playing;
        self.services.media_controls.set_playback(playing, target);
        self.notify_playback(cx);
    }

    pub fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.services.audio.set_volume(volume.clamp(0.0, 1.0));
        self.snapshot = self.services.audio.snapshot();
        self.notify_playback(cx);
    }

    pub fn adjust_volume(&mut self, delta: f32, cx: &mut Context<Self>) {
        let next = (self.snapshot.volume + delta).clamp(0.0, 1.0);
        self.set_volume(next, cx);
    }

    pub fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.services.audio.set_muted(!self.snapshot.muted);
        self.snapshot = self.services.audio.snapshot();
        self.notify_playback(cx);
    }

    pub fn set_rate(&mut self, rate: f32, cx: &mut Context<Self>) {
        self.services.audio.set_rate(rate.clamp(0.5, 2.0));
        self.snapshot = self.services.audio.snapshot();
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
        // Cancel any in-flight URL resolution and stop the previous audio stream BEFORE
        // aborting the previous cache fill so stale streams never starve permits or emit
        // spurious "streaming download aborted" errors.
        self.cancel_active_resolve();
        self.cancel_active_auto_lyrics();
        self.lyrics_match_outcome = None;
        self.audio_generation = 0;
        self.services.audio.stop();
        if let Some(prev) = self.active_prepared.take() {
            prev.abort();
        }
        if let Some(prev_remote) = self.active_remote_range.take() {
            prev_remote.abort();
        }
        self.snapshot = self.services.audio.snapshot();
        self.resolve_request_id = self.resolve_request_id.wrapping_add(1);
        let req_id = self.resolve_request_id;
        self.current_track_audio_path = None;
        self.last_reported_heartbeat_track = None;
        self.lyrics = LyricsData::default();
        self.lyrics_offset_secs = 0.0;
        self.lyrics_loading = true;
        self.current_audio_badge = None;
        self.current_track_liked = false;
        let keep_pages = matches!(
            &track.source,
            TrackSource::BiliVideo { bvid, .. }
                if !self.current_video_pages.is_empty()
                    && self.queue.items().iter().any(|t| matches!(&t.source, TrackSource::BiliVideo { bvid: b, .. } if b == bvid))
        );
        if !keep_pages {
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

        self.load_lyrics_for_track(&track, req_id, false, cx);

        if let TrackSource::BiliVideo { ref bvid, .. } = track.source
            && !bvid.is_empty()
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
                            let pages = bili.get_video_pagelist(&bvid).await.ok();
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
                        if state.resolve_request_id != req_id {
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
        let resolve_handle = services.rt.spawn({
            let services = services.clone();
            let track = track.clone();
            let cancel = cancel.clone();
            async move {
                resolve_audio_source(&services, &track, quality, report_history, cancel).await
            }
        });
        self.active_resolve_cancel = Some(cancel.clone());
        self.active_resolve_abort = Some(resolve_handle.abort_handle());

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let resolve_res = resolve_handle.await;

            let _ = this.update(cx, |state, cx| {
                if state.resolve_request_id != req_id {
                    if let Ok(Ok(resolved)) = resolve_res {
                        resolved.abort();
                    }
                    return;
                }
                state.active_resolve_cancel = None;
                state.active_resolve_abort = None;
                match resolve_res {
                    Ok(Ok(resolved)) => {
                        state.active_prepared = resolved.prepared;
                        state.active_remote_range = resolved.remote_range;
                        state.current_track_audio_path = resolved.file_path;
                        state.current_audio_badge = resolved.audio_badge;
                        let audio_gen = state.services.audio.play(resolved.source, 0.0);
                        state.audio_generation = audio_gen;
                        state.snapshot = state.services.audio.snapshot();
                        state.update_os_media_metadata(&track);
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

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = services
                .rt
                .spawn({
                    let services = services.clone();
                    async move {
                        if !force_rematch {
                            for key in std::iter::once(primary_key.as_str())
                                .chain(legacy_key.as_deref())
                            {
                                if let Ok(Some(cached)) = load_cached_lyrics(&services.store, key)
                                    && is_usable_cached_lyrics(&cached)
                                {
                                    let protected = is_protected_cached_lyrics(&cached);
                                    let saved_offset_secs = (cached.offset / 1000.0).clamp(-30.0, 30.0);
                                    let mut raw = cached;
                                    raw.offset = 0.0;
                                    let data = raw.data();
                                    if !data.lines.is_empty() {
                                        return Ok::<
                                            (LyricsData, f64, bool, LyricsLoadMeta),
                                            anyhow::Error,
                                        >((
                                            data,
                                            saved_offset_secs,
                                            false,
                                            LyricsLoadMeta {
                                                from_protected_cache: protected,
                                                matched_candidate: None,
                                                match_score: None,
                                            },
                                        ));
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
                            let is_cc = matched.lyrics.source.as_deref() == Some("bilibili-cc");
                            let cached = lyrics_data_to_cached(&matched.lyrics, 0.0, false);
                            let _ = save_cached_lyrics(
                                &services.store,
                                &primary_key,
                                &cached,
                                force_rematch,
                            );
                            return Ok((
                                matched.lyrics,
                                0.0,
                                true,
                                LyricsLoadMeta {
                                    from_protected_cache: is_cc,
                                    matched_candidate: matched.matched_candidate,
                                    match_score: Some(matched.score),
                                },
                            ));
                        }
                        Ok((
                            LyricsData::default(),
                            0.0,
                            true,
                            LyricsLoadMeta {
                                from_protected_cache: false,
                                matched_candidate: None,
                                match_score: None,
                            },
                        ))
                    }
                })
                .await;

            let _ = this.update(cx, |state, cx| {
                let matches_current = state
                    .current_track()
                    .is_some_and(|t| t.id == track_id);
                if matches_current && state.resolve_request_id == req_id {
                    state.lyrics_loading = false;
                    if let Ok(Ok((data, saved_offset, fresh, meta))) = res {
                        let found = !data.lines.is_empty();
                        let source_label = lyrics_source_display(data.source.as_deref());
                        state.lyrics = data;
                        state.lyrics_offset_secs = saved_offset;
                        state.lyrics_match_outcome = Some(LyricsMatchOutcome {
                            req_id,
                            from_protected_cache: meta.from_protected_cache,
                            has_lyrics: found,
                            matched_candidate: meta.matched_candidate,
                            match_score: meta.match_score,
                            auto_align_triggered: false,
                        });
                        if force_rematch && fresh {
                            if found {
                                state.show_toast(
                                    format!("智能匹配成功（来源：{source_label}）"),
                                    false,
                                    cx,
                                );
                            } else {
                                state.show_toast("未找到匹配歌词，可尝试手动搜索或声纹对齐", true, cx);
                            }
                        }
                        state.maybe_trigger_auto_voiceprint_align(cx);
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
        let req_id = self.resolve_request_id;
        self.cancel_active_auto_lyrics();
        self.lyrics_match_outcome = None;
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
        self.cancel_active_auto_lyrics();
        self.lyrics_match_outcome = None;
        let services = self.services.clone();
        let expected_track_id = track.id.clone();
        let (primary_key, _) = lyrics_cache_keys(&track);
        self.lyrics_loading = true;
        self.show_toast("正在获取 B 站 CC 字幕…", false, cx);
        cx.notify();

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = services
                .rt
                .spawn({
                    let services = services.clone();
                    async move {
                        let cc = services.bili.get_video_subtitles(&bvid, cid).await?;
                        if let Some(data) = cc
                            && !data.lines.is_empty()
                        {
                            let cached = lyrics_data_to_cached(&data, 0.0, true);
                            let _ = save_cached_lyrics(&services.store, &primary_key, &cached, true);
                            return Ok::<Option<LyricsData>, anyhow::Error>(Some(data));
                        }
                        Ok(None)
                    }
                })
                .await;
            let _ = this.update(cx, |state, cx| {
                if !state.current_track().is_some_and(|t| t.id == expected_track_id) {
                    return;
                }
                state.lyrics_loading = false;
                match res {
                    Ok(Ok(Some(data))) => {
                        state.lyrics = data;
                        state.lyrics_offset_secs = 0.0;
                        if matches!(state.modal, ActiveModal::LyricsSearch) {
                            state.close_modal(cx);
                        }
                        state.show_toast("已应用 B 站 CC 字幕", false, cx);
                    }
                    Ok(Ok(None)) => state.show_toast("该视频没有可用的 CC 字幕", false, cx),
                    Ok(Err(e)) => state.show_toast(format!("获取 CC 字幕失败: {e}"), true, cx),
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
        self.cancel_active_auto_lyrics();
        self.lyrics_match_outcome = None;
        let services = self.services.clone();
        let expected_track_id = track.id.clone();
        let (primary_key, _) = lyrics_cache_keys(&track);
        self.lyrics_loading = true;
        cx.notify();

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = services
                .rt
                .spawn({
                    let services = services.clone();
                    async move {
                        let data = services.lyrics.fetch(&candidate).await?;
                        let cached = lyrics_data_to_cached(&data, 0.0, true);
                        let _ = save_cached_lyrics(&services.store, &primary_key, &cached, true);
                        Ok::<LyricsData, anyhow::Error>(data)
                    }
                })
                .await;
            let _ = this.update(cx, |state, cx| {
                let still_current = state
                    .current_track()
                    .is_some_and(|t| t.id == expected_track_id);
                if !still_current {
                    return;
                }
                state.lyrics_loading = false;
                match res {
                    Ok(Ok(data)) => {
                        state.lyrics = data;
                        state.lyrics_offset_secs = 0.0;
                        if matches!(state.modal, ActiveModal::LyricsSearch) {
                            state.close_modal(cx);
                        }
                        state.show_toast("已应用新歌词", false, cx);
                    }
                    Ok(Err(e)) => state.show_toast(format!("歌词加载失败: {e}"), true, cx),
                    Err(e) => state.show_toast(format!("歌词任务异常: {e}"), true, cx),
                }
                state.notify_playback(cx);
            });
        })
        .detach();
    }

    pub fn trigger_auto_lyrics(&mut self, cx: &mut Context<Self>) {
        let hint = self.current_lyrics_hint();
        self.start_auto_lyrics(false, hint, cx);
    }

    fn current_lyrics_hint(&self) -> Option<LyricsHint> {
        let outcome = self.lyrics_match_outcome.as_ref()?;
        if outcome.req_id != self.resolve_request_id || self.lyrics.lines.is_empty() {
            return None;
        }
        let candidate = outcome.matched_candidate.clone()?;
        Some(LyricsHint {
            candidate,
            lyrics: self.lyrics.clone(),
        })
    }

    fn maybe_trigger_auto_voiceprint_align(&mut self, cx: &mut Context<Self>) {
        if !self.settings.auto_voiceprint_align || self.auto_lyrics_running {
            return;
        }
        let req_id = self.resolve_request_id;
        let Some(outcome) = self.lyrics_match_outcome.as_ref() else {
            return;
        };
        if outcome.req_id != req_id
            || outcome.from_protected_cache
            || outcome.auto_align_triggered
        {
            return;
        }
        // Only auto-trigger once audio is ready or actively streaming (never for on-demand range streams).
        if self.active_remote_range.is_some() || self.audio_path_or_stream().is_err() {
            return;
        }
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        let actual_duration = (self.snapshot.duration_secs > 0.0)
            .then_some(self.snapshot.duration_secs)
            .or_else(|| (track.duration_secs > 0.0).then_some(track.duration_secs));
        // Cap automatic background alignment at 15 minutes (manual button still supports up to 30 min).
        if actual_duration.is_some_and(|d| d > 15.0 * 60.0) {
            return;
        }
        let part_title = match &track.source {
            TrackSource::BiliVideo { part_title, .. } => part_title.as_deref(),
            _ => None,
        };
        let effective_title = effective_search_title(&track.title, part_title);
        let matched_duration = outcome
            .matched_candidate
            .as_ref()
            .and_then(|c| c.duration_secs);
        if !should_auto_align(
            &effective_title,
            outcome.has_lyrics,
            matched_duration,
            actual_duration,
            outcome.match_score,
        ) {
            return;
        }
        let hint = self.current_lyrics_hint();
        if let Some(outcome_mut) = self.lyrics_match_outcome.as_mut() {
            outcome_mut.auto_align_triggered = true;
        }
        self.start_auto_lyrics(true, hint, cx);
    }

    fn start_auto_lyrics(
        &mut self,
        silent: bool,
        hint: Option<LyricsHint>,
        cx: &mut Context<Self>,
    ) {
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        if self.auto_lyrics_running {
            return;
        }
        let wait_target = match self.audio_path_or_stream() {
            Ok(target) => target,
            Err(msg) => {
                if !silent {
                    self.show_toast(msg, true, cx);
                }
                return;
            }
        };
        self.auto_lyrics_running = true;
        if !silent {
            self.show_toast("正在执行声纹自动对齐歌词…", false, cx);
        }
        let services = self.services.clone();
        let expected_track_id = track.id.clone();
        let expected_req_id = self.resolve_request_id;
        let (primary_key, _) = lyrics_cache_keys(&track);
        let part_title = match &track.source {
            TrackSource::BiliVideo { part_title, .. } => part_title.as_deref(),
            _ => None,
        };
        let effective_title = effective_search_title(&track.title, part_title);
        let ffmpeg_path = (!self.settings.ffmpeg_path.trim().is_empty())
            .then(|| PathBuf::from(self.settings.ffmpeg_path.trim()));

        let svc = services.clone();
        let task_handle = services.rt.spawn(async move {
            let audio_path = wait_for_audio_target(wait_target).await?;
            run_auto_lyrics_task(
                svc,
                primary_key,
                audio_path,
                effective_title,
                track.artist.clone(),
                ffmpeg_path,
                hint,
            )
            .await
        });
        self.active_auto_lyrics_abort = Some(task_handle.abort_handle());
        self.notify_ui(cx);

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = task_handle.await;

            let _ = this.update(cx, |state, cx| {
                let still_current = state.resolve_request_id == expected_req_id
                    && state
                        .current_track()
                        .is_some_and(|t| t.id == expected_track_id);
                if !still_current {
                    return;
                }
                state.auto_lyrics_running = false;
                state.active_auto_lyrics_abort = None;
                match res {
                    Ok(Ok(aligned)) => {
                        state.lyrics = aligned.lyrics;
                        state.lyrics_offset_secs = 0.0;
                        if let Some(outcome) = state.lyrics_match_outcome.as_mut()
                            && outcome.req_id == expected_req_id
                        {
                            outcome.from_protected_cache = true;
                            outcome.has_lyrics = true;
                        }
                        state.show_toast(
                            format!(
                                "{}（偏移 {:+.2}s · 置信度 {:.0}%）",
                                if silent {
                                    "已自动声纹对齐歌词"
                                } else {
                                    "自动对齐成功"
                                },
                                aligned.offset_secs,
                                aligned.confidence * 100.0
                            ),
                            false,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        if silent {
                            log::debug!("background auto voiceprint alignment skipped: {e}");
                        } else {
                            state.show_toast(format!("自动对齐失败: {e}"), true, cx);
                        }
                    }
                    Err(e) if e.is_cancelled() => {}
                    Err(e) => {
                        if !silent {
                            state.show_toast(format!("自动对齐任务异常: {e}"), true, cx);
                        }
                    }
                }
                state.notify_playback(cx);
                state.notify_ui(cx);
            });
        })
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
        if self.active_remote_range.is_some() {
            return Err("超长音频按需流式播放暂不支持声纹自动对齐，可使用手动搜索或 B 站 CC 字幕");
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
                    while let Ok(ev) = rx.try_recv() {
                        match ev {
                            AudioEvent::TrackEnded { generation } => ended_gen = Some(generation),
                            AudioEvent::Error {
                                generation,
                                message,
                            } => err_msg = Some((generation, message)),
                            AudioEvent::StateChanged(_) => {}
                        }
                    }
                }

                let ok = this.update(cx, |state, cx| {
                    let prev_pos = state.snapshot.position_secs;
                    let prev_state = state.snapshot.state;
                    state.snapshot = state.services.audio.snapshot();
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
                            MediaControlAction::Play => state.services.audio.resume(),
                            MediaControlAction::Pause => state.services.audio.pause(),
                            MediaControlAction::Toggle => state.toggle_play(cx),
                            MediaControlAction::Next => state.next_track(false, cx),
                            MediaControlAction::Previous => state.prev_track(cx),
                            MediaControlAction::Stop => state.services.audio.stop(),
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
                            PlaybackState::Loading | PlaybackState::Ended | PlaybackState::Error => {
                            }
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

fn lyrics_cache_keys(track: &TrackItem) -> (String, Option<String>) {
    match &track.source {
        TrackSource::BiliVideo { bvid, cid, .. } if *cid > 0 => (
            format!("{bvid}-{cid}"),
            Some(track.id.clone()),
        ),
        _ => (track.id.clone(), None),
    }
}

struct LyricsLoadMeta {
    from_protected_cache: bool,
    matched_candidate: Option<LyricsCandidate>,
    match_score: Option<i32>,
}

struct LyricsMatchOutcome {
    req_id: u64,
    from_protected_cache: bool,
    has_lyrics: bool,
    matched_candidate: Option<LyricsCandidate>,
    match_score: Option<i32>,
    auto_align_triggered: bool,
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
            let deadline = Instant::now() + Duration::from_secs(45);
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                if aborted.load(std::sync::atomic::Ordering::Acquire) {
                    anyhow::bail!("音频缓冲已取消");
                }
                if Instant::now() >= deadline {
                    anyhow::bail!("等待音频缓冲超时，请稍后重试");
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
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
    if cached
        .extra
        .get("manual")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return true;
    }
    matches!(
        cached.source.as_deref(),
        Some("manual" | "auto" | "bilibili-cc")
    )
}

fn is_usable_cached_lyrics(cached: &CachedLyrics) -> bool {
    if is_protected_cached_lyrics(cached) {
        return true;
    }
    cached
        .extra
        .get("matcherVersion")
        .and_then(|v| v.as_u64())
        .is_some_and(|v| v >= u64::from(SMART_MATCHER_VERSION))
}

async fn run_auto_lyrics_task(
    services: Arc<Services>,
    track_key: String,
    audio_path: PathBuf,
    title: String,
    artist: String,
    ffmpeg_path: Option<PathBuf>,
    hint: Option<LyricsHint>,
) -> anyhow::Result<biu_core::AutoLyricsResult> {
    let auto_client = AutoLyrics {
        bili: &services.bili,
        lyrics: &services.lyrics,
        media_cache: &services.media_cache,
        ffmpeg: ffmpeg_path.as_deref(),
    };
    let aligned =
        run_auto_lyrics_with_hint(&auto_client, &audio_path, &title, &artist, hint).await?;
    let cached = lyrics_data_to_cached(&aligned.lyrics, 0.0, false);
    let _ = save_cached_lyrics(&services.store, &track_key, &cached, false);
    Ok(aligned)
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

/// Tracks at or above 15 minutes (or >128 MiB estimated size) stream on demand via HTTP `Range`
/// so multi-hour concerts and >1 GiB Hi-Res FLAC play immediately and seek in one request without
/// downloading the entire file to disk.
const RANGE_STREAM_DURATION_SECS: f64 = 15.0 * 60.0;
const RANGE_STREAM_ESTIMATED_BYTES: u64 = 128 * 1024 * 1024;

struct ResolvedAudio {
    source: AudioSource,
    prepared: Option<PreparedAudio>,
    remote_range: Option<Arc<RemoteRangeSource>>,
    file_path: Option<PathBuf>,
    audio_badge: Option<String>,
}

impl ResolvedAudio {
    fn abort(&self) {
        if let Some(ref prep) = self.prepared {
            prep.abort();
        }
        if let Some(ref remote) = self.remote_range {
            remote.abort();
        }
    }
}

fn should_prefer_range_stream(duration_secs: f64, bandwidth_bps: u64) -> bool {
    if duration_secs.is_finite() && duration_secs >= RANGE_STREAM_DURATION_SECS {
        return true;
    }
    if duration_secs.is_finite() && duration_secs > 0.0 && bandwidth_bps > 0 {
        let est_bytes = (duration_secs * (bandwidth_bps as f64 / 8.0)) as u64;
        if est_bytes > RANGE_STREAM_ESTIMATED_BYTES {
            return true;
        }
    }
    false
}

async fn resolve_audio_source(
    services: &Services,
    track: &TrackItem,
    quality: biu_core::AudioQuality,
    report_history: bool,
    cancel: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<ResolvedAudio> {
    let is_cancelled = || cancel.load(std::sync::atomic::Ordering::Acquire);
    if is_cancelled() {
        anyhow::bail!("playback resolve cancelled");
    }
    match &track.source {
        TrackSource::LocalFile { path, .. } => {
            let p = PathBuf::from(path);
            if !p.exists() {
                anyhow::bail!("本地文件不存在: {path}");
            }
            Ok(ResolvedAudio {
                source: AudioSource::File(p.clone()),
                prepared: None,
                remote_range: None,
                file_path: Some(p),
                audio_badge: None,
            })
        }
        TrackSource::BiliAudio { sid } => {
            let info = services.bili.get_audio_playurl(*sid).await?;
            if is_cancelled() {
                anyhow::bail!("playback resolve cancelled");
            }
            let badge = info
                .streams
                .first()
                .and_then(|s| (s.id == 3 || s.codecs == "flac").then(|| "无损".to_string()));
            let dur = info.duration_secs.unwrap_or(track.duration_secs);
            let bw = info.streams.first().map(|s| s.bandwidth).unwrap_or(0);
            if let Some(ready) = lookup_cached_ready(services, &info.urls).await {
                return Ok(ResolvedAudio {
                    audio_badge: badge,
                    ..ready
                });
            }
            if should_prefer_range_stream(dur, bw)
                && let Ok(remote) = probe_range_stream(services, &info.urls, &cancel).await
            {
                return Ok(ResolvedAudio {
                    source: AudioSource::RemoteRange(remote.clone()),
                    prepared: None,
                    remote_range: Some(remote),
                    file_path: None,
                    audio_badge: badge,
                });
            }
            let mut last_err = None;
            for url in &info.urls {
                if is_cancelled() {
                    anyhow::bail!("playback resolve cancelled");
                }
                match prepare_stream_from_url(services, url, &cancel).await {
                    Ok((src, prep, path)) => {
                        return Ok(ResolvedAudio {
                            source: src,
                            prepared: prep,
                            remote_range: None,
                            file_path: path,
                            audio_badge: badge,
                        });
                    }
                    Err(e) => {
                        if biu_core::media_cache::is_oversized_error(&e) {
                            if let Ok(remote) =
                                probe_range_stream(services, &info.urls, &cancel).await
                            {
                                return Ok(ResolvedAudio {
                                    source: AudioSource::RemoteRange(remote.clone()),
                                    prepared: None,
                                    remote_range: Some(remote),
                                    file_path: None,
                                    audio_badge: badge,
                                });
                            }
                            return Err(e);
                        }
                        last_err = Some(e);
                    }
                }
            }
            Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未获取到音频直链")))
        }
        TrackSource::BiliVideo { bvid, aid, cid, .. } => {
            let (resolved_aid, resolved_cid, view_dur) = if *cid > 0 {
                (*aid, *cid, track.duration_secs)
            } else {
                let view = services.bili.get_video_view(bvid).await?;
                let first_page = view.pages.first();
                let first_cid = first_page
                    .map(|p| p.cid)
                    .or(match view.track.source {
                        TrackSource::BiliVideo { cid, .. } => Some(cid),
                        _ => None,
                    })
                    .unwrap_or(0);
                let resolved_aid = match view.track.source {
                    TrackSource::BiliVideo { aid, .. } => aid,
                    _ => *aid,
                };
                let dur = first_page
                    .map(|p| p.duration)
                    .filter(|d| *d > 0.0)
                    .unwrap_or(view.track.duration_secs);
                (resolved_aid, first_cid, dur)
            };
            if is_cancelled() {
                anyhow::bail!("playback resolve cancelled");
            }
            if resolved_cid == 0 {
                anyhow::bail!("无法解析视频分 P cid");
            }
            if report_history && resolved_aid > 0 {
                let bili = services.bili.clone();
                tokio::spawn(async move {
                    let _ = bili.report_heartbeat(resolved_aid, resolved_cid, 0).await;
                });
            }
            let info = services.bili.get_playurl(bvid, resolved_cid, quality).await?;
            let duration_secs = info
                .duration_secs
                .filter(|d| d.is_finite() && *d > 0.0)
                .unwrap_or(view_dur);
            let mut last_err = None;
            let mut tried = std::collections::HashSet::new();
            for stream in &info.streams {
                if is_cancelled() {
                    anyhow::bail!("playback resolve cancelled");
                }
                let badge = match stream.id {
                    30251 => Some("无损".to_string()),
                    30250 => Some("杜比".to_string()),
                    _ => None,
                };
                // 1. Always use an already-cached complete disk file if available (zero network).
                if let Some(ready) = lookup_cached_ready(services, &stream.urls).await {
                    return Ok(ResolvedAudio {
                        audio_badge: badge,
                        ..ready
                    });
                }
                // 2. For long/large tracks (e.g. 2-hour concerts or >1 GiB Hi-Res FLAC), stream
                //    on demand via HTTP Range so playback starts in ~100 ms and seeking to any
                //    timestamp takes a single Range request.
                if should_prefer_range_stream(duration_secs, stream.bandwidth) {
                    match probe_range_stream(services, &stream.urls, &cancel).await {
                        Ok(remote) => {
                            return Ok(ResolvedAudio {
                                source: AudioSource::RemoteRange(remote.clone()),
                                prepared: None,
                                remote_range: Some(remote),
                                file_path: None,
                                audio_badge: badge,
                            });
                        }
                        Err(e) => {
                            if is_cancelled() {
                                return Err(e);
                            }
                            last_err = Some(e);
                        }
                    }
                }
                // 3. Regular tracks (or fallback if CDN rejected Range): progressive MediaCache.
                for url in &stream.urls {
                    if is_cancelled() {
                        anyhow::bail!("playback resolve cancelled");
                    }
                    if !tried.insert(url.as_str().to_string()) {
                        continue;
                    }
                    match prepare_stream_from_url(services, url, &cancel).await {
                        Ok((src, prep, path)) => {
                            return Ok(ResolvedAudio {
                                source: src,
                                prepared: prep,
                                remote_range: None,
                                file_path: path,
                                audio_badge: badge,
                            });
                        }
                        Err(e) => {
                            let oversized = biu_core::media_cache::is_oversized_error(&e);
                            last_err = Some(e);
                            if oversized {
                                // Even if duration metadata was missing, fall back to HTTP Range
                                // for this oversized stream before downgrading quality.
                                if !should_prefer_range_stream(duration_secs, stream.bandwidth)
                                    && let Ok(remote) =
                                        probe_range_stream(services, &stream.urls, &cancel).await
                                {
                                    return Ok(ResolvedAudio {
                                        source: AudioSource::RemoteRange(remote.clone()),
                                        prepared: None,
                                        remote_range: Some(remote),
                                        file_path: None,
                                        audio_badge: badge,
                                    });
                                }
                                for skipped in &stream.urls {
                                    tried.insert(skipped.as_str().to_string());
                                }
                                break;
                            }
                        }
                    }
                }
            }
            for url in &info.urls {
                if is_cancelled() {
                    anyhow::bail!("playback resolve cancelled");
                }
                if !tried.insert(url.as_str().to_string()) {
                    continue;
                }
                match prepare_stream_from_url(services, url, &cancel).await {
                    Ok((src, prep, path)) => {
                        return Ok(ResolvedAudio {
                            source: src,
                            prepared: prep,
                            remote_range: None,
                            file_path: path,
                            audio_badge: None,
                        });
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未获取到可用音频流")))
        }
    }
}

async fn lookup_cached_ready(services: &Services, urls: &[url::Url]) -> Option<ResolvedAudio> {
    let first = urls.first()?;
    if !services.bili.is_media_url_allowed(first) {
        return None;
    }
    let prepared = services.media_cache.lookup_ready(first).await?;
    if let PreparedAudio::Ready { ref path, .. } = prepared {
        let p = path.clone();
        return Some(ResolvedAudio {
            source: AudioSource::File(p.clone()),
            prepared: Some(prepared),
            remote_range: None,
            file_path: Some(p),
            audio_badge: None,
        });
    }
    None
}

async fn probe_range_stream(
    services: &Services,
    urls: &[url::Url],
    cancel: &Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<Arc<RemoteRangeSource>> {
    let bili = services.bili.clone();
    RemoteRangeSource::probe(
        urls.to_vec(),
        services.bili.media_client(),
        services.rt.handle().clone(),
        move |u| bili.is_media_url_allowed(u),
        Some(cancel.clone()),
    )
    .await
}

async fn prepare_stream_from_url(
    services: &Services,
    url: &url::Url,
    cancel: &Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<(AudioSource, Option<PreparedAudio>, Option<PathBuf>)> {
    let bili = services.bili.clone();
    let prepared = services
        .media_cache
        .prepare_audio_file_cancellable(
            url.clone(),
            services.bili.media_client(),
            move |u| bili.is_media_url_allowed(u),
            Some(cancel.clone()),
        )
        .await?;

    match &prepared {
        PreparedAudio::Ready { path, .. } => {
            let p = path.clone();
            Ok((AudioSource::File(p.clone()), Some(prepared), Some(p)))
        }
        PreparedAudio::Streaming {
            path,
            total_bytes,
            done,
            aborted,
            error,
        } => {
            let p = path.clone();
            let src = AudioSource::StreamingFile {
                path: p.clone(),
                total_bytes: (*total_bytes > 0).then_some(*total_bytes),
                done: done.clone(),
                aborted: aborted.clone(),
                error: error.clone(),
            };
            Ok((src, Some(prepared), Some(p)))
        }
    }
}

fn load_search_history(store: &Store) -> Vec<String> {
    store
        .read("search-history")
        .ok()
        .and_then(|v| v.get("items").cloned())
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}
