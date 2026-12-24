//! Application state and the background work around it: discovery, library scan, media
//! server, command dispatch and 1 Hz transport polling.

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rune::task;
use rune::{AppHandle, FileDialogOptions, Image, ImageCache, Latest, Live, PointerPress, TextEdit, Tx, Waker};

use crate::desktop;
use crate::library;
use crate::logging;
use crate::model::{LibraryTab, Playback, SettingsTab, Speaker, Tab, Track, TransportKind, hash_str};
use crate::navidrome;
use crate::network;
use crate::server::MediaServer;
use crate::sonos;
use crate::theme::ThemeChoice;

/// Tracks blocking Sonos commands independently of Rune's UI updates. The quit cleanup can wait
/// for this count without needing to join threads owned by Rune's shared task pool.
#[derive(Default)]
struct CommandTracker {
    pending: Mutex<usize>,
    idle: Condvar,
}

impl CommandTracker {
    fn start(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *pending += 1;
    }

    fn finish(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        *pending = pending.saturating_sub(1);
        self.idle.notify_all();
    }

    fn is_idle(&self) -> bool {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) == 0
    }

    fn wait_for_idle(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        while *pending > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next, _) = self
                .idle
                .wait_timeout(pending, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            pending = next;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LastTrack {
    speaker_id: String,
    track_id: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RestoreStatus {
    #[default]
    Unknown,
    Matching,
    External,
}

#[derive(Debug, Default)]
struct Restore {
    last: Option<LastTrack>,
    status: RestoreStatus,
    needs_rebind: bool,
}

impl Restore {
    fn observe(&mut self, speaker_id: &str, playback: &Playback) {
        let matches = self.last.as_ref().is_some_and(|last| {
            last.speaker_id == speaker_id
                && playback.rustonos_track_id == Some(last.track_id)
        });
        if matches {
            self.status = RestoreStatus::Matching;
        } else if playback.rustonos_track_id.is_some() || playback.has_track() {
            self.status = RestoreStatus::External;
            self.needs_rebind = false;
        }
    }

    fn track<'a>(
        &self,
        speaker_id: &str,
        playback: &Playback,
        library: &'a [Track],
        empty_queue: bool,
    ) -> Option<&'a Track> {
        if !empty_queue || self.status != RestoreStatus::Matching {
            return None;
        }
        let last = self.last.as_ref()?;
        if last.speaker_id != speaker_id || playback.rustonos_track_id != Some(last.track_id) {
            return None;
        }
        library.iter().find(|track| track.id == last.track_id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueActionContext {
    pub track_id: u64,
    pub speaker_id: String,
    pub generation: u64,
}

#[derive(Clone, Debug)]
pub struct TrackContextMenu {
    pub track_id: u64,
    pub point: PointerPress,
    speaker_id: String,
    generation: u64,
}

impl TrackContextMenu {
    pub fn action_context(&self) -> QueueActionContext {
        QueueActionContext {
            track_id: self.track_id,
            speaker_id: self.speaker_id.clone(),
            generation: self.generation,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueAction {
    End,
    Next,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueuePlanKind {
    Existing,
    Empty,
}

#[derive(Clone, Debug)]
struct QueuePlanCore {
    speaker_id: String,
    generation: u64,
    kind: QueuePlanKind,
    selected: Track,
    current: Option<Track>,
    action: QueueAction,
    expected_track_no: u32,
    expected_first: u32,
    expected_length: u32,
    after: Vec<Track>,
    current_after: Option<usize>,
}

#[derive(Clone, Debug)]
struct QueueEditPlan {
    speaker_id: String,
    generation: u64,
    kind: QueuePlanKind,
    selected: Track,
    current: Option<Track>,
    selected_url: String,
    action: QueueAction,
    expected_track_no: u32,
    expected_first: u32,
    expected_length: u32,
    after: Vec<Track>,
    current_after: Option<usize>,
}

pub struct State {
    pub handle: AppHandle<State>,

    // Local media server that Sonos pulls audio from.
    pub server: Option<MediaServer>,
    pub server_error: Option<String>,

    // Network card used for SSDP discovery and media-server URLs.
    pub interfaces: Vec<network::Interface>,
    pub network_interface: Option<String>,
    pub network: network::Current,

    // Speakers.
    pub speakers: Vec<Speaker>,
    pub active: Option<usize>,
    pub scanning: bool,
    pub scan: Latest<Vec<Speaker>>,
    speaker_chosen: bool,

    // Library.
    pub library: Vec<Track>,
    pub library_loading: bool,
    pub library_scan: Latest<Vec<Track>>,
    pub library_tab: LibraryTab,
    pub query: TextEdit,
    pub visible: Vec<usize>,
    pub visible_keys: Vec<String>,
    pub importing: bool,

    // Navidrome (Subsonic) server library.
    pub nav_url: TextEdit,
    pub nav_user: TextEdit,
    pub nav_password: TextEdit,
    pub nav_config: Option<navidrome::Config>,
    pub nav_loading: bool,
    pub nav_error: Option<String>,
    pub nav_scan: Latest<Result<Vec<Track>, String>>,
    pub nav_random: Latest<Result<Vec<Track>, String>>,
    pub random_loading: bool,
    /// Rune's decoded album art, keyed by Navidrome `coverArt` id.
    pub images: Option<ImageCache>,
    pub logo: Option<Image>,
    pub covers: HashMap<String, Image>,
    cover_pending: HashSet<String>,
    cover_failed: HashSet<String>,

    // Playback.
    pub playback: Playback,
    pub queue: Vec<Track>,
    pub current: Option<usize>,
    /// Local metadata for the queue track that is playing, when we started it.
    pub now_track: Option<Track>,
    queue_mirror_valid: bool,
    playback_generation: u64,
    queue_edit_in_flight: bool,
    queue_edit_generation: u64,
    /// Frame clock when `playback.position` was last confirmed by the speaker or a command.
    position_synced_at: f64,
    /// Consecutive status samples pointing away from the mirrored queue; avoids treating one
    /// transient `TRANSITIONING` sample between queue tracks as an external playback change.
    external_change_streak: u8,
    restore: Restore,
    /// (speaker id, status result): stale answers from a previously selected speaker are dropped.
    pub status: Latest<(String, Result<Playback, String>)>,
    pub volume: f32,
    pub dragging_volume: bool,
    pub seek_preview: Option<u32>,
    pub last_request: f64,

    // PC audio: Windows loopback streamed straight to the active speaker.
    pub desktop_enabled: bool,
    desktop_capture: Option<desktop::Capture>,
    /// Speaker commands currently in flight; status polling pauses so stale state
    /// cannot overwrite optimistic updates.
    pub pending: usize,
    /// Shared with command workers so queued work can be skipped and expected shutdown errors
    /// can be distinguished from real command failures.
    close_requested: Arc<AtomicBool>,
    commands: Arc<CommandTracker>,

    // View.
    pub tab: Tab,
    pub theme: ThemeChoice,
    pub settings_open: bool,
    pub settings_tab: SettingsTab,
    pub track_menu: Option<TrackContextMenu>,
    pub logs: Vec<String>,
    log_version: u64,
    pub frame: f64,
    pub toast: Option<(String, f64)>,
    pub drop_hover: bool,
    /// Now Playing's scroll-driven collapsing player, updated without view rebuilds.
    pub now_hero_scale: Live<f32>,
    pub now_hero_opacity: Live<f32>,
    pub now_bar_opacity: Live<f32>,
    pub now_bar_offset: Live<[f32; 2]>,
    pub now_queue_pad: Live<f32>,
    pub now_scroll_tail: Live<f32>,
    /// Headless snapshot fixtures: poll stops talking to real devices.
    pub demo: bool,
}

impl State {
    pub fn new(handle: AppHandle<State>) -> Self {
        let (server, server_error) = match MediaServer::start() {
            Ok(server) => (Some(server), None),
            Err(err) => (None, Some(err)),
        };
        let interfaces = network::interfaces();
        let network = network::choose(&interfaces, None);
        if let Some(server) = &server {
            server.set_ip(network.ip);
        }
        let mut state = State {
            handle,
            server,
            server_error,
            interfaces,
            network_interface: None,
            network,
            speakers: Vec::new(),
            active: None,
            scanning: false,
            scan: Latest::default(),
            speaker_chosen: false,
            library: Vec::new(),
            library_loading: false,
            library_scan: Latest::default(),
            library_tab: LibraryTab::All,
            query: TextEdit::new(""),
            visible: Vec::new(),
            visible_keys: Vec::new(),
            importing: false,
            nav_url: TextEdit::new(""),
            nav_user: TextEdit::new(""),
            nav_password: TextEdit::new(""),
            nav_config: None,
            nav_loading: false,
            nav_error: None,
            nav_scan: Latest::default(),
            nav_random: Latest::default(),
            random_loading: false,
            images: None,
            logo: None,
            covers: HashMap::new(),
            cover_pending: HashSet::new(),
            cover_failed: HashSet::new(),
            playback: Playback::default(),
            queue: Vec::new(),
            current: None,
            now_track: None,
            queue_mirror_valid: false,
            playback_generation: 0,
            queue_edit_in_flight: false,
            queue_edit_generation: 0,
            position_synced_at: 0.0,
            external_change_streak: 0,
            restore: Restore::default(),
            status: Latest::default(),
            volume: 0.35,
            dragging_volume: false,
            seek_preview: None,
            last_request: -10.0,
            desktop_enabled: false,
            desktop_capture: None,
            pending: 0,
            close_requested: Arc::new(AtomicBool::new(false)),
            commands: Arc::new(CommandTracker::default()),
            tab: Tab::NowPlaying,
            theme: ThemeChoice::System,
            settings_open: false,
            settings_tab: SettingsTab::Network,
            track_menu: None,
            logs: logging::snapshot(),
            log_version: logging::version(),
            frame: 0.0,
            toast: None,
            drop_hover: false,
            now_hero_scale: Live::new(1.0),
            now_hero_opacity: Live::new(1.0),
            now_bar_opacity: Live::new(0.0),
            now_bar_offset: Live::new([0.0, -crate::ui::NOW_BAR_H]),
            now_queue_pad: Live::new(0.0),
            now_scroll_tail: Live::new(0.0),
            demo: false,
        };
        state.rebuild_visible();
        state
    }

    pub fn active_speaker(&self) -> Option<&Speaker> {
        self.active.and_then(|i| self.speakers.get(i))
    }

    fn is_shutting_down(&self) -> bool {
        self.close_requested.load(Ordering::Acquire)
    }

    pub fn toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), self.frame));
    }

    pub fn rebuild_visible(&mut self) {
        if self.track_menu.as_ref().is_some_and(|menu| {
            !self.library.iter().any(|track| track.id == menu.track_id)
                || self.active_speaker().map(|speaker| speaker.id.as_str())
                    != Some(menu.speaker_id.as_str())
                || menu.generation != self.playback_generation
        }) {
            self.track_menu = None;
        }
        if self.library_tab == LibraryTab::Navidrome && self.nav_config.is_none() {
            self.library_tab = LibraryTab::All;
        }
        let query = self.query.text.clone();
        let tab = self.library_tab;
        self.visible.clear();
        self.visible_keys.clear();
        for (i, track) in self.library.iter().enumerate() {
            let in_tab = match tab {
                LibraryTab::All => true,
                LibraryTab::Local => track.remote_url.is_none(),
                LibraryTab::Navidrome => track.remote_url.is_some(),
            };
            if in_tab && track.find(&query) {
                self.visible.push(i);
                self.visible_keys.push(format!("lib-{}", track.id));
            }
        }
    }

    pub fn set_waker(&mut self, waker: Waker) {
        if self.images.is_none() {
            let cache = ImageCache::new(waker.clone());
            self.logo = Some(cache.load_scaled(crate::ui::APP_ICON_PNG, 30.0, 3.0));
            self.images = Some(cache);
        }
        self.scan.set_waker(waker.clone());
        self.library_scan.set_waker(waker.clone());
        self.nav_scan.set_waker(waker.clone());
        self.nav_random.set_waker(waker.clone());
        self.status.set_waker(waker);
    }

    fn request_covers(&mut self, tracks: &[Track]) {
        if self.is_shutting_down() {
            return;
        }
        let Some(config) = self.nav_config.clone() else {
            return;
        };
        let mut batch = Vec::new();
        for track in tracks {
            let Some(id) = &track.cover_id else {
                continue;
            };
            if id.is_empty()
                || self.covers.contains_key(id)
                || self.cover_pending.contains(id)
                || self.cover_failed.contains(id)
                || batch.iter().any(|queued: &String| queued == id)
            {
                continue;
            }
            self.cover_pending.insert(id.clone());
            batch.push(id.clone());
        }
        if batch.is_empty() {
            return;
        }
        let pending_ids = batch.clone();
        let handle = self.handle.clone();
        let closing = Arc::clone(&self.close_requested);
        let spawned = task::spawn("cover art", move || {
            for id in batch {
                if closing.load(Ordering::Acquire) {
                    break;
                }
                let result = navidrome::fetch_cover(&config, &id, 400);
                let key = id.clone();
                let update_closing = Arc::clone(&closing);
                handle.update(move |s: &mut State, tx: &mut Tx| {
                    if update_closing.load(Ordering::Acquire) {
                        return;
                    }
                    s.cover_pending.remove(&key);
                    match result {
                        Ok(bytes) => {
                            if let Some(cache) = &s.images {
                                let image = cache.load(bytes);
                                s.covers.insert(key, image);
                            } else {
                                s.cover_failed.insert(key);
                            }
                        }
                        Err(err) => {
                            logging::push(format!("Cover art: {}", short_error(&err)));
                            s.cover_failed.insert(key);
                        }
                    }
                    tx.instant();
                });
            }
        });
        if let Err(err) = spawned {
            for id in pending_ids {
                self.cover_pending.remove(&id);
            }
            logging::push(format!("Cover art task failed: {err}"));
        }
    }

    pub fn start_scan(&mut self) {
        if self.is_shutting_down() {
            return;
        }
        self.scanning = true;
        let interface = self.network.interface.as_ref().map(|iface| iface.ip);
        self.scan.request(interface, sonos::discover);
    }

    /// Re-enumerates network cards and applies the saved/effective card to the media server.
    pub fn refresh_network(&mut self) {
        self.interfaces = network::interfaces();
        self.network = network::choose(&self.interfaces, self.network_interface.as_deref());
        if let Some(server) = &self.server {
            server.set_ip(self.network.ip);
        }
    }

    pub fn start_library_scan(&mut self) {
        if self.is_shutting_down() || self.library_loading {
            return;
        }
        self.library_loading = true;
        self.library_scan.request((), |_| library::scan_default());
    }

    pub fn request_status(&mut self) {
        if self.is_shutting_down() {
            return;
        }
        let Some(speaker) = self.active_speaker().cloned() else {
            return;
        };
        if self.status.is_busy() || self.pending > 0 {
            return;
        }
        self.status.request(speaker, |speaker| {
            let id = speaker.id.clone();
            (id, sonos::status(&speaker))
        });
    }
}

/// Called once before the first frame. Starts discovery and the library scan.
pub fn setup(s: &mut State, waker: Waker) {
    s.set_waker(waker);
    if s.demo {
        return;
    }
    logging::push("Rustonos started");
    if let Some(path) = logging::file_path() {
        logging::push(format!("Log file: {}", path.display()));
    }
    if let Some(err) = &s.server_error {
        logging::push(format!("Media server: {}", short_error(err)));
    }
    load_prefs(s);
    s.refresh_network();
    log_network(s);
    s.start_scan();
    s.start_library_scan();
    if saved_navidrome_config(s).is_some_and(|config| config.is_complete()) {
        begin_navidrome_scan(s);
    }
}

fn apply_restored_track(
    queue: &mut Vec<Track>,
    current: &mut Option<usize>,
    now_track: &mut Option<Track>,
    queue_mirror_valid: &mut bool,
    needs_rebind: &mut bool,
    track: Track,
) {
    // The restored track is metadata for Now Playing, not a complete editable Sonos queue.
    queue.clear();
    *current = None;
    *now_track = Some(track);
    *queue_mirror_valid = false;
    *needs_rebind = true;
}

fn restore_last_track(s: &mut State) {
    let empty_queue = s.queue.is_empty() && s.now_track.is_none() && !s.desktop_enabled;
    if !matches!(
        s.playback.transport,
        TransportKind::Direct | TransportKind::SonosQueue
    ) {
        return;
    }
    let Some(speaker) = s.active_speaker().cloned() else {
        return;
    };
    let Some(track) = s
        .restore
        .track(&speaker.id, &s.playback, &s.library, empty_queue)
        .cloned()
    else {
        return;
    };
    if let Some(server) = &s.server {
        server.register(std::slice::from_ref(&track));
    }
    apply_restored_track(
        &mut s.queue,
        &mut s.current,
        &mut s.now_track,
        &mut s.queue_mirror_valid,
        &mut s.restore.needs_rebind,
        track.clone(),
    );
    s.request_covers(std::slice::from_ref(&track));
    logging::push(format!("Restored last track: {}", track.title));
}

pub fn is_restored_track(s: &State) -> bool {
    s.restore.needs_rebind
        && s.restore.status == RestoreStatus::Matching
        && s.now_track.is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueCurrent {
    Found(usize),
    Pending,
    Stale,
}

fn text_matches(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// Some Sonos firmware rewrites queue item ids and resource URLs when reporting
/// `GetPositionInfo`, so metadata is a second way to recognize one of our queue tracks.
fn track_matches_playback(track: &Track, playback: &Playback) -> bool {
    if playback.title.trim().is_empty() || !text_matches(&track.title, &playback.title) {
        return false;
    }
    let artist_ok = playback.artist.trim().is_empty()
        || track.artist.trim().is_empty()
        || text_matches(&track.artist, &playback.artist);
    let album_ok = playback.album.trim().is_empty()
        || track.album.trim().is_empty()
        || text_matches(&track.album, &playback.album);
    artist_ok && album_ok
}

fn queue_current_index(queue: &[Track], playback: &Playback) -> QueueCurrent {
    let by_number = playback.track_no.checked_sub(1).and_then(|index| {
        let index = index as usize;
        queue
            .get(index)
            .filter(|track| Some(track.id) == playback.rustonos_track_id)
            .map(|_| index)
    });
    if let Some(index) = by_number {
        return QueueCurrent::Found(index);
    }
    if let Some(track_id) = playback.rustonos_track_id {
        let mut matches = queue
            .iter()
            .enumerate()
            .filter(|(_, track)| track.id == track_id);
        if let (Some((index, _)), None) = (matches.next(), matches.next()) {
            return QueueCurrent::Found(index);
        }
    }
    let by_number_metadata = playback.track_no.checked_sub(1).and_then(|index| {
        let index = index as usize;
        queue
            .get(index)
            .filter(|track| track_matches_playback(track, playback))
            .map(|_| index)
    });
    if let Some(index) = by_number_metadata {
        return QueueCurrent::Found(index);
    }
    let mut by_metadata = queue
        .iter()
        .enumerate()
        .filter(|(_, track)| track_matches_playback(track, playback));
    if let (Some((index, _)), None) = (by_metadata.next(), by_metadata.next()) {
        return QueueCurrent::Found(index);
    }
    if playback.rustonos_track_id.is_some() {
        let duplicated_in_queue = queue
            .iter()
            .any(|track| Some(track.id) == playback.rustonos_track_id);
        return if playback.track_no != 0 || duplicated_in_queue {
            QueueCurrent::Stale
        } else {
            QueueCurrent::Pending
        };
    }
    QueueCurrent::Pending
}

fn playback_changed_externally(
    queue: &[Track],
    previous: &Playback,
    current_track: Option<u64>,
    playback: &Playback,
) -> bool {
    let reported_track = playback.rustonos_track_id;
    match (previous.transport, playback.transport) {
        (TransportKind::SonosQueue, TransportKind::SonosQueue) => {
            let Some(reported) = reported_track else {
                return false;
            };
            let known_track = queue.iter().any(|track| track.id == reported)
                || queue
                    .iter()
                    .any(|track| track_matches_playback(track, playback));
            current_track.is_some()
                && playback.track_no != 0
                && !known_track
        }
        (TransportKind::Direct, TransportKind::Direct) => {
            current_track.is_some()
                && reported_track.is_some()
                && current_track != reported_track
        }
        (TransportKind::SonosQueue, TransportKind::Direct) => {
            let direct_single_track = queue.len() == 1
                && reported_track.is_some()
                && reported_track == Some(queue[0].id);
            current_track.is_some()
                && (reported_track.is_some() || playback.has_track())
                && !direct_single_track
        }
        (TransportKind::Direct, TransportKind::SonosQueue) => {
            let Some(reported) = reported_track else {
                return false;
            };
            let known_track = queue.iter().any(|track| track.id == reported)
                || queue
                    .iter()
                    .any(|track| track_matches_playback(track, playback));
            current_track.is_some() && !known_track
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectMirrorOutcome {
    AdoptOneTrack,
    Invalidate,
}

fn reconcile_direct_mirror(queue: &[Track], playback: &Playback) -> DirectMirrorOutcome {
    if queue.len() == 1 && playback.rustonos_track_id == Some(queue[0].id) {
        DirectMirrorOutcome::AdoptOneTrack
    } else {
        DirectMirrorOutcome::Invalidate
    }
}

fn reconcile_queue_status(s: &mut State, playback: &mut Playback) {
    match playback.transport {
        TransportKind::SonosQueue => {
            if !s.queue_mirror_valid {
                return;
            }
            match queue_current_index(&s.queue, playback) {
                QueueCurrent::Found(index) => {
                    let track = s.queue[index].clone();
                    let changed = s.current != Some(index)
                        || s.now_track.as_ref() != Some(&track);
                    s.current = Some(index);
                    s.now_track = Some(track.clone());
                    playback.rustonos_track_id = Some(track.id);
                    if changed {
                        s.seek_preview = None;
                        s.request_covers(std::slice::from_ref(&track));
                        remember_last_track(s, track.id);
                    }
                }
                QueueCurrent::Pending => {}
                QueueCurrent::Stale => {}
            }
        }
        TransportKind::Direct => {
            if !s.queue_mirror_valid {
                return;
            }
            match reconcile_direct_mirror(&s.queue, playback) {
                DirectMirrorOutcome::AdoptOneTrack => {
                    s.current = Some(0);
                    s.now_track = Some(s.queue[0].clone());
                    playback.rustonos_track_id = Some(s.queue[0].id);
                }
                DirectMirrorOutcome::Invalidate => {
                    if playback.has_track() {
                        s.queue_mirror_valid = false;
                        s.queue.clear();
                        s.current = None;
                        s.now_track = None;
                        s.track_menu = None;
                    }
                }
            }
        }
        TransportKind::Unknown => {}
    }
}

/// Called at the start of every frame. Returns true when state changed.
pub fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    s.frame = now;
    if s.demo || s.is_shutting_down() {
        return false;
    }
    let mut changed = false;

    let log_version = logging::version();
    if log_version != s.log_version {
        s.log_version = log_version;
        s.logs = logging::snapshot();
        changed = true;
    }

    if s.desktop_enabled && !s.server.as_ref().is_some_and(|srv| srv.stream().is_active()) {
        let err = s.server.as_ref().and_then(|srv| srv.stream().error());
        stop_desktop_capture(s);
        match err {
            Some(err) => {
                logging::push(format!("PC audio capture failed: {err}"));
                s.toast(format!("PC audio: {}", short_error(&err)));
            }
            None => s.toast("PC audio capture stopped."),
        }
        s.reset_playback_view();
        changed = true;
        tx.instant();
    }

    if let Some(found) = s.scan.take() {
        let previous = s.active_speaker().map(|sp| sp.id.clone());
        logging::push(format!("Discovered {} Sonos speaker(s)", found.len()));
        s.speakers = found;
        s.scanning = false;
        s.active = previous
            .as_ref()
            .and_then(|id| s.speakers.iter().position(|sp| &sp.id == id))
            .or_else(|| {
                (!s.speaker_chosen)
                    .then(|| s.restore.last.as_ref())
                    .flatten()
                    .and_then(|last| s.speakers.iter().position(|sp| sp.id == last.speaker_id))
            })
            .or_else(|| (!s.speakers.is_empty()).then_some(0));
        if let Some(speaker) = s.active_speaker() {
            logging::push(format!("Selected speaker: {} ({})", speaker.room, speaker.model));
        }
        // A different speaker is selected: its playback is not our local queue.
        if s.active_speaker().map(|sp| sp.id.clone()) != previous {
            stop_desktop_capture(s);
            s.reset_playback_view();
        }
        if s.speakers.is_empty() {
            s.toast("No Sonos speaker answered. Check Wi-Fi and try again.");
        }
        changed = true;
        tx.instant();
    }

    if let Some(tracks) = s.library_scan.take() {
        logging::push(format!("Library scan: {} track(s)", tracks.len()));
        if let Some(server) = &s.server {
            server.register(&tracks);
        }
        let remote: Vec<Track> = s
            .library
            .drain(..)
            .filter(|track| track.remote_url.is_some())
            .collect();
        s.library = tracks;
        s.library.extend(remote);
        library::sort(&mut s.library);
        s.library_loading = false;
        s.rebuild_visible();
        changed = true;
        tx.instant();
    }

    if let Some(result) = s.nav_scan.take() {
        s.nav_loading = false;
        match result {
            Ok(tracks) => {
                let count = tracks.len();
                if let Some(server) = &s.server {
                    server.register(&tracks);
                }
                s.library.retain(|track| track.remote_url.is_none());
                s.library.extend(tracks);
                library::sort(&mut s.library);
                s.nav_error = None;
                logging::push(format!("Navidrome: {count} track(s) loaded"));
                s.toast(format!("Navidrome: {count} track(s) loaded."));
                s.rebuild_visible();
            }
            Err(err) => {
                logging::push(format!("Navidrome sync failed: {}", short_error(&err)));
                s.toast(format!("Navidrome: {}", short_error(&err)));
                s.nav_error = Some(err);
            }
        }
        changed = true;
        tx.instant();
    }

    if let Some(result) = s.nav_random.take() {
        s.random_loading = false;
        match result {
            Ok(tracks) if !tracks.is_empty() => {
                logging::push(format!("Navidrome: playing {} random track(s)", tracks.len()));
                play_queue(s, tracks, 0);
            }
            Ok(_) => {
                s.toast("Navidrome returned no random songs; shuffling the library.");
                play_random_library(s);
            }
            Err(err) => {
                logging::push(format!("Navidrome random failed: {}", short_error(&err)));
                s.toast(format!("Navidrome random: {}", short_error(&err)));
                play_random_library(s);
            }
        }
        changed = true;
        tx.instant();
    }

    if let Some((id, result)) = s.status.take() {
        let current = s.active_speaker().map(|sp| sp.id == id).unwrap_or(false);
        // Ignore answers from a speaker that is no longer selected, or that landed while
        // one of our commands was still changing the speaker state.
        if current && s.pending == 0 {
            match result {
                Ok(mut playback) => {
                    if !s.dragging_volume && playback.volume >= 0.0 {
                        s.volume = playback.volume;
                    }
                    let external_candidate = s.queue_mirror_valid
                        && playback_changed_externally(
                            &s.queue,
                            &s.playback,
                            s.now_track.as_ref().map(|track| track.id),
                            &playback,
                        );
                    if external_candidate {
                        s.external_change_streak = s.external_change_streak.saturating_add(1);
                        if s.external_change_streak >= 2 {
                            logging::push("Playback changed outside Rustonos; queue cleared");
                            s.external_change_streak = 0;
                            s.queue_mirror_valid = false;
                            s.queue.clear();
                            s.current = None;
                            s.now_track = None;
                            s.track_menu = None;
                        }
                    } else {
                        s.external_change_streak = 0;
                        reconcile_queue_status(s, &mut playback);
                    }
                    if s.queue_mirror_valid {
                        if let Some(index) = s.current {
                            if let Some(track) = s.queue.get(index) {
                                let changed = s.now_track.as_ref() != Some(track)
                                    || s.restore.last.as_ref().is_some_and(|last| {
                                        last.speaker_id != id || last.track_id != track.id
                                    });
                                s.now_track = Some(track.clone());
                                if changed {
                                    remember_last_track(s, track.id);
                                }
                            }
                        }
                    }
                    s.restore.observe(&id, &playback);
                    let preview = s.seek_preview;
                    s.playback = playback;
                    if let Some(preview) = preview {
                        s.playback.position = preview;
                    }
                    s.position_synced_at = now;
                }
                Err(err) => {
                    logging::push(format!("Speaker status failed: {}", short_error(&err)));
                    if s.toast.is_none() {
                        s.toast(format!("Speaker: {}", short_error(&err)));
                    }
                }
            }
            s.last_request = now;
            changed = true;
        } else if current {
            // A command finished while this status was in flight: poll again next tick.
            s.last_request = -10.0;
        }
    }

    restore_last_track(s);

    if s.active.is_some() {
        let interval = status_poll_interval(s);
        if s.pending == 0 && now - s.last_request > interval && !s.status.is_busy() {
            s.last_request = now;
            s.request_status();
        }
        if s.pending > 0 {
            tx.wake_after(Duration::from_millis(200));
        } else if interval < 0.5 {
            tx.wake_after(Duration::from_millis(250));
        } else {
            tx.wake_after(Duration::from_millis(950));
        }
    }

    // Interpolate the progress bar between 1 Hz speaker status samples. Paused playback does
    // not need timer frames.
    if s.playback.is_playing() && !s.desktop_enabled {
        changed = true;
        tx.wake_after(Duration::from_millis(100));
    }

    if let Some((_, at)) = &s.toast {
        if now - at > 4.8 {
            s.toast = None;
            changed = true;
        } else {
            tx.wake_after(Duration::from_millis(700));
        }
    }

    if s.tab == Tab::Logs {
        tx.wake_after(Duration::from_millis(300));
    }

    changed
}

fn status_poll_interval(s: &State) -> f64 {
    if s.external_change_streak > 0 {
        return 0.25;
    }
    if matches!(s.playback.state.as_str(), "TRANSITIONING") {
        return 0.35;
    }
    if s.queue_mirror_valid && s.current.is_some() && s.playback.rustonos_track_id.is_none() {
        return 0.35;
    }
    if s.playback.is_playing() && !s.desktop_enabled {
        let duration = current_duration(s);
        if duration > 0 {
            let remaining = duration as f32 - elapsed_precise(s);
            if remaining <= 2.0 {
                return 0.3;
            }
        }
    }
    0.9
}

/// Starts shutdown only after Rune has accepted the quit. This avoids leaving the app in a
/// closing state if a Windows session-end request is refused by another application.
pub fn on_quit_cleanup(s: &mut State, cleanup: rune::QuitCleanup, _tx: &mut Tx) {
    let first = !s.close_requested.swap(true, Ordering::AcqRel);
    s.scan.cancel();
    s.library_scan.cancel();
    s.nav_scan.cancel();
    s.nav_random.cancel();
    s.status.cancel();
    if first {
        logging::push("Rustonos closing");
    }

    let speaker = if s.demo {
        None
    } else {
        s.active_speaker().cloned()
    };
    let capture = s.desktop_capture.take();
    let capture_was_on = s.desktop_enabled || capture.is_some();
    s.desktop_enabled = false;
    let server = s.server.take();
    let commands = Arc::clone(&s.commands);
    let spawned = std::thread::Builder::new()
        .name("rustonos-shutdown".into())
        .spawn(move || {
            if let Some(capture) = capture {
                capture.stop();
            }
            if capture_was_on {
                logging::push("PC audio capture stopped");
            }

            // Do not wait forever for a slow SOAP request. If a command is still running, skip
            // the best-effort Stop rather than racing it; closing the media server still ends the
            // stream and the process teardown closes any remaining sockets.
            commands.wait_for_idle(Duration::from_secs(2));
            if commands.is_idle() {
                if let Some(speaker) = speaker {
                    // Stopping is best-effort during exit. In particular, do not log a second
                    // network error when the speaker or the old command is already gone.
                    let _ = sonos::stop(&speaker);
                }
            }
            if let Some(mut server) = server {
                server.shutdown();
            }
            logging::push("Rustonos stopped");
            cleanup.finish();
        });
    if let Err(err) = spawned {
        // Dropping the failed closure also drops `cleanup`, releasing Rune's quit barrier.
        logging::push(format!("Could not start application shutdown: {err}"));
    }
}

fn stop_desktop_capture(s: &mut State) {
    let was_on = s.desktop_enabled || s.desktop_capture.is_some();
    s.desktop_enabled = false;
    if let Some(capture) = s.desktop_capture.take() {
        capture.stop();
    }
    if was_on {
        logging::push("PC audio capture stopped");
    }
}

impl State {
    fn reset_playback_view(&mut self) {
        self.playback_generation = self.playback_generation.wrapping_add(1);
        self.queue_mirror_valid = false;
        self.queue_edit_in_flight = false;
        self.track_menu = None;
        self.restore.status = RestoreStatus::Unknown;
        self.restore.needs_rebind = false;
        self.playback = Playback::default();
        self.queue.clear();
        self.current = None;
        self.now_track = None;
        self.seek_preview = None;
        self.position_synced_at = self.frame;
        self.external_change_streak = 0;
        self.last_request = -10.0;
        self.request_status();
    }
}

pub fn short_error(err: &str) -> String {
    let err = err.trim();
    if err.is_empty() {
        "unknown error".into()
    } else {
        err.chars().take(140).collect()
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Picks the speaker with index `index` and starts polling it.
pub fn select_speaker(s: &mut State, index: usize, tx: &mut Tx) {
    if s.is_shutting_down() {
        return;
    }
    if index >= s.speakers.len() || s.active == Some(index) {
        return;
    }
    if let Some(speaker) = s.speakers.get(index) {
        logging::push(format!("Select speaker: {} ({})", speaker.room, speaker.model));
    }
    let was_desktop = s.desktop_enabled;
    let previous = was_desktop.then(|| s.active_speaker().cloned()).flatten();
    if was_desktop {
        stop_desktop_capture(s);
    }
    s.active = Some(index);
    s.speaker_chosen = true;
    s.reset_playback_view();
    if let Some(old) = previous {
        let closing = Arc::clone(&s.close_requested);
        let commands = Arc::clone(&s.commands);
        s.commands.start();
        let spawned = task::spawn("stop PC audio", move || {
            if !closing.load(Ordering::Acquire) {
                let _ = sonos::stop(&old);
            }
            commands.finish();
        });
        if spawned.is_err() {
            s.commands.finish();
        }
    }
    if was_desktop {
        start_desktop_audio(s);
    }
    tx.request_poll();
}

pub fn scan_again(s: &mut State, tx: &mut Tx) {
    s.start_scan();
    tx.request_poll();
}

/// Opens the Settings dialog and refreshes the network-card list.
pub fn open_settings(s: &mut State, tx: &mut Tx) {
    open_settings_tab(s, tx, s.settings_tab);
}

/// Opens the Settings dialog on the Navidrome server tab.
pub fn open_navidrome_settings(s: &mut State, tx: &mut Tx) {
    open_settings_tab(s, tx, SettingsTab::Navidrome);
}

fn open_settings_tab(s: &mut State, tx: &mut Tx, tab: SettingsTab) {
    if !s.demo {
        s.refresh_network();
    }
    s.track_menu = None;
    s.settings_open = true;
    s.settings_tab = tab;
    tx.instant();
}

/// Closes the Settings dialog.
pub fn close_settings(s: &mut State, tx: &mut Tx) {
    s.settings_open = false;
    tx.instant();
}

/// Applies a theme immediately and remembers it for the next launch.
pub fn select_theme(s: &mut State, tx: &mut Tx, choice: ThemeChoice) {
    if s.theme == choice {
        return;
    }
    s.theme = choice;
    if !s.demo {
        save_theme_pref(s);
    }
    tx.instant();
}

/// Picks the network card used for SSDP discovery and media URLs, saves it and rescans.
pub fn select_network_interface(s: &mut State, tx: &mut Tx, name: Option<String>) {
    if s.network_interface == name {
        return;
    }
    s.network_interface = name;
    if s.demo {
        s.network = network::choose(&s.interfaces, s.network_interface.as_deref());
    } else {
        save_network_pref(s);
        s.refresh_network();
        log_network(s);
        s.start_scan();
    }
    if let Some(iface) = &s.network.interface {
        s.toast(format!(
            "Using network card {} ({}){}.",
            iface.name,
            iface.ip,
            if s.network.automatic { ", automatic" } else { "" }
        ));
    }
    tx.request_poll();
}

fn log_network(s: &State) {
    let choice = match &s.network.interface {
        Some(iface) => format!(
            "{} ({}){}",
            iface.name,
            iface.ip,
            if s.network.automatic { " [automatic]" } else { "" }
        ),
        None => format!("{} (no interface detected)", s.network.ip),
    };
    logging::push(format!("Network card: {choice}"));
}

/// Runs a speaker command on a worker thread and reports failures in the toast bar.
fn run_command<F>(s: &mut State, label: &'static str, command: F)
where
    F: FnOnce(Speaker) -> Result<(), String> + Send + 'static,
{
    run_command_with_generation(s, label, None, command);
}

fn run_command_with_generation<F>(
    s: &mut State,
    label: &'static str,
    generation: Option<u64>,
    command: F,
)
where
    F: FnOnce(Speaker) -> Result<(), String> + Send + 'static,
{
    if s.is_shutting_down() {
        return;
    }
    let Some(speaker) = s.active_speaker().cloned() else {
        s.toast("Select a Sonos speaker first.");
        return;
    };
    let handle = s.handle.clone();
    let closing = Arc::clone(&s.close_requested);
    let update_closing = Arc::clone(&closing);
    let commands = Arc::clone(&s.commands);
    // Drop a status answer requested before this mutation so it cannot land afterward.
    s.status.cancel();
    s.commands.start();
    s.pending += 1;
    let spawned = task::spawn(label, move || {
        // A command still queued in Rune's task pool must not reach the speaker after quit.
        let result = if closing.load(Ordering::Acquire) {
            Ok(())
        } else {
            command(speaker)
        };
        commands.finish();
        handle.update(move |s: &mut State, tx: &mut Tx| {
            if update_closing.load(Ordering::Acquire) {
                return;
            }
            s.pending = s.pending.saturating_sub(1);
            if let Err(err) = result {
                if generation.is_some_and(|generation| s.playback_generation == generation) {
                    s.queue_mirror_valid = false;
                    s.track_menu = None;
                }
                logging::push(format!("Sonos command {label} failed: {err}"));
                s.toast(format!("{label}: {}", short_error(&err)));
            }
            s.last_request = -10.0;
            tx.request_poll();
        });
    });
    if let Err(err) = spawned {
        s.commands.finish();
        s.pending = s.pending.saturating_sub(1);
        if generation.is_some_and(|generation| s.playback_generation == generation) {
            s.queue_mirror_valid = false;
            s.track_menu = None;
        }
        s.toast(format!("Could not start {label}: {err}"));
    }
}

fn media_urls(s: &State, tracks: &[Track]) -> Option<Vec<String>> {
    let server = s.server.as_ref()?;
    Some(
        tracks
            .iter()
            .map(|track| format!("{}?rustonos=1", server.url_for(track)))
            .collect(),
    )
}

pub fn open_track_menu(s: &mut State, track_id: u64, point: PointerPress, tx: &mut Tx) {
    let Some(speaker) = s.active_speaker() else {
        s.toast("Select a Sonos speaker first.");
        return;
    };
    if !s.library.iter().any(|track| track.id == track_id) {
        return;
    }
    s.track_menu = Some(TrackContextMenu {
        track_id,
        point,
        speaker_id: speaker.id.clone(),
        generation: s.playback_generation,
    });
    tx.instant();
}

pub fn close_track_menu(s: &mut State, tx: &mut Tx) {
    s.track_menu = None;
    tx.instant();
}

fn owned_current(s: &State) -> Option<(usize, Track)> {
    if !s.queue_mirror_valid {
        return None;
    }
    let index = s.current?;
    let track = s.queue.get(index)?.clone();
    (s.now_track.as_ref()? == &track
        && s.playback.rustonos_track_id == Some(track.id))
    .then_some((index, track))
}

fn build_queue_plan(
    queue: &[Track],
    current: Option<(usize, Track)>,
    playback: &Playback,
    selected: Track,
    action: QueueAction,
) -> Result<(QueuePlanKind, Vec<Track>, Option<usize>, usize), String> {
    let (kind, after, current_after, expected_first) = match playback.transport {
        TransportKind::SonosQueue => {
            let (index, _) = current.ok_or_else(|| {
                "The speaker queue is not synchronized. Play a track from the library first."
                    .to_string()
            })?;
            if playback.track_no == 0 || playback.track_no as usize != index + 1 {
                return Err("The speaker queue changed. Open the track menu again.".into());
            }
            let insert_at = match action {
                QueueAction::End => queue.len(),
                QueueAction::Next => index + 1,
            };
            let mut after = queue.to_vec();
            after.insert(insert_at, selected);
            (QueuePlanKind::Existing, after, Some(index), insert_at + 1)
        }
        TransportKind::Direct => {
            if current.is_some()
                || !queue.is_empty()
                || playback.rustonos_track_id.is_some()
                || playback.has_track()
                || matches!(
                    playback.state.as_str(),
                    "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING"
                )
            {
                return Err(
                    "Queue editing is unavailable for direct playback. Play a track from Rustonos to start a Sonos queue."
                        .into(),
                );
            }
            (QueuePlanKind::Empty, vec![selected], Some(0), 1)
        }
        TransportKind::Unknown => {
            return Err("Waiting for the speaker status. Try again shortly.".into());
        }
    };
    if after.len() > MAX_QUEUE {
        return Err(format!("Queue is full ({MAX_QUEUE} tracks)."));
    }
    Ok((kind, after, current_after, expected_first))
}

fn plan_queue_action_core(
    context: &QueueActionContext,
    active_speaker_id: Option<&str>,
    generation: u64,
    library: &[Track],
    queue: &[Track],
    current: Option<(usize, Track)>,
    playback: &Playback,
    action: QueueAction,
) -> Result<QueuePlanCore, String> {
    let speaker_id = active_speaker_id
        .ok_or_else(|| "Select a Sonos speaker first.".to_string())?;
    if speaker_id != context.speaker_id || generation != context.generation {
        return Err("The speaker or playback changed. Open the track menu again.".into());
    }
    let selected = library
        .iter()
        .find(|track| track.id == context.track_id)
        .cloned()
        .ok_or_else(|| "This track is no longer in the library.".to_string())?;
    let (kind, after, current_after, expected_first) =
        build_queue_plan(queue, current.clone(), playback, selected.clone(), action)?;
    let (current_track, expected_track_no) = match kind {
        QueuePlanKind::Existing => {
            let (_, track) = current.ok_or_else(|| "Open the track menu again.".to_string())?;
            (Some(track), playback.track_no)
        }
        QueuePlanKind::Empty => (None, 0),
    };
    Ok(QueuePlanCore {
        speaker_id: speaker_id.to_string(),
        generation,
        kind,
        selected,
        current: current_track,
        action,
        expected_track_no,
        expected_first: expected_first as u32,
        expected_length: after.len() as u32,
        after,
        current_after,
    })
}

fn plan_queue_edit(
    s: &State,
    context: &QueueActionContext,
    action: QueueAction,
) -> Result<QueueEditPlan, String> {
    if s.queue_edit_in_flight || s.pending > 0 {
        return Err("Wait for the current speaker command to finish.".into());
    }
    if s.desktop_enabled || s.desktop_capture.is_some() {
        return Err("Stop PC audio before changing the queue.".into());
    }
    if s.server.is_none() {
        return Err("Local media server is not running. Restart Rustonos.".into());
    }
    let core = plan_queue_action_core(
        context,
        s.active_speaker().map(|speaker| speaker.id.as_str()),
        s.playback_generation,
        &s.library,
        &s.queue,
        owned_current(s),
        &s.playback,
        action,
    )?;
    let selected_url = media_urls(s, std::slice::from_ref(&core.selected))
        .and_then(|urls| urls.into_iter().next())
        .ok_or_else(|| "Could not build the track URL.".to_string())?;
    Ok(QueueEditPlan {
        speaker_id: core.speaker_id,
        generation: core.generation,
        kind: core.kind,
        selected: core.selected,
        current: core.current,
        selected_url,
        action: core.action,
        expected_track_no: core.expected_track_no,
        expected_first: core.expected_first,
        expected_length: core.expected_length,
        after: core.after,
        current_after: core.current_after,
    })
}

pub fn queue_action_status(
    s: &State,
    context: &QueueActionContext,
    action: QueueAction,
) -> Result<(), String> {
    plan_queue_edit(s, context, action).map(|_| ())
}

fn execute_queue_edit(
    speaker: &Speaker,
    plan: &QueueEditPlan,
    closing: &AtomicBool,
) -> Result<(), sonos::QueueEditError> {
    match plan.kind {
        QueuePlanKind::Existing => {
            let current = plan.current.as_ref().ok_or_else(|| sonos::QueueEditError {
                message: "Missing current track".into(),
                may_have_changed: false,
            })?;
            let insert = match plan.action {
                QueueAction::End => sonos::QueueInsert::End,
                // Insert immediately before the track after the current one.
                QueueAction::Next => sonos::QueueInsert::At(plan.expected_first),
            };
            sonos::add_to_queue(
                speaker,
                current.id,
                plan.expected_track_no,
                &plan.selected,
                &plan.selected_url,
                insert,
                plan.expected_first,
                plan.expected_length,
            )?;
            Ok(())
        }
        QueuePlanKind::Empty => sonos::start_queue(
            speaker,
            &plan.selected,
            &plan.selected_url,
            closing,
        )
        .map(|_| ()),
    }
}

fn apply_queue_edit(s: &mut State, plan: QueueEditPlan) {
    s.playback_generation = s.playback_generation.wrapping_add(1);
    s.track_menu = None;
    s.queue_mirror_valid = true;
    s.external_change_streak = 0;
    s.queue = plan.after;
    s.current = plan.current_after;
    s.playback.transport = TransportKind::SonosQueue;
    match plan.kind {
        QueuePlanKind::Existing => {
            // The speaker added one track. Keep the current track, position and transport state.
            s.toast(match plan.action {
                QueueAction::End => "Added to the end of the queue.",
                QueueAction::Next => "Will play next.",
            });
        }
        QueuePlanKind::Empty => {
            let track = plan.selected;
            s.now_track = Some(track.clone());
            s.playback = Playback {
                state: "PLAYING".into(),
                title: track.title.clone(),
                artist: track.artist.clone(),
                album: track.album.clone(),
                position: 0,
                duration: track.secs,
                volume: s.volume,
                track_no: 1,
                rustonos_track_id: Some(track.id),
                transport: TransportKind::SonosQueue,
            };
            s.seek_preview = None;
            s.position_synced_at = s.frame;
            s.tab = Tab::NowPlaying;
            s.request_covers(std::slice::from_ref(&track));
            remember_last_track(s, track.id);
        }
    }
}

pub fn queue_track(s: &mut State, context: QueueActionContext, action: QueueAction) {
    let plan = match plan_queue_edit(s, &context, action) {
        Ok(plan) => plan,
        Err(err) => {
            s.track_menu = None;
            logging::push(format!("Queue action failed: {err}"));
            s.toast(err);
            return;
        }
    };
    s.track_menu = None;
    let Some(speaker) = s.active_speaker().cloned() else {
        return;
    };
    if let Some(server) = &s.server {
        let mut tracks = vec![plan.selected.clone()];
        if let Some(current) = &plan.current {
            tracks.push(current.clone());
        }
        server.register(&tracks);
    }
    let handle = s.handle.clone();
    let closing = Arc::clone(&s.close_requested);
    let update_closing = Arc::clone(&closing);
    let commands = Arc::clone(&s.commands);
    let worker_plan = plan.clone();
    s.status.cancel();
    s.commands.start();
    s.pending += 1;
    s.queue_edit_in_flight = true;
    s.queue_edit_generation = s.queue_edit_generation.wrapping_add(1);
    let edit_generation = s.queue_edit_generation;
    let spawned = task::spawn("queue track", move || {
        let result = if closing.load(Ordering::Acquire) {
            Err(sonos::QueueEditError {
                message: "application is shutting down".into(),
                may_have_changed: false,
            })
        } else {
            execute_queue_edit(&speaker, &worker_plan, &closing)
        };
        commands.finish();
        handle.update(move |s: &mut State, tx: &mut Tx| {
            if update_closing.load(Ordering::Acquire) {
                return;
            }
            s.pending = s.pending.saturating_sub(1);
            if s.queue_edit_generation == edit_generation {
                s.queue_edit_in_flight = false;
            }
            let current = s.active_speaker().map(|speaker| speaker.id.as_str())
                == Some(plan.speaker_id.as_str())
                && s.playback_generation == plan.generation;
            match result {
                Ok(()) if current => apply_queue_edit(s, plan),
                Ok(_) => {}
                Err(err) => {
                    if current && err.may_have_changed {
                        s.queue_mirror_valid = false;
                        s.track_menu = None;
                    }
                    logging::push(format!("Sonos queue command failed: {}", err.message));
                    s.toast(format!("Queue: {}", short_error(&err.message)));
                }
            }
            s.last_request = -10.0;
            tx.request_poll();
        });
    });
    if let Err(err) = spawned {
        s.commands.finish();
        s.pending = s.pending.saturating_sub(1);
        s.queue_edit_in_flight = false;
        s.toast(format!("Could not start queue command: {err}"));
    }
}

/// Sends `queue` to the active speaker, starting at 0-based `index`.
pub fn play_queue(s: &mut State, queue: Vec<Track>, index: usize) {
    if s.is_shutting_down() {
        return;
    }
    if s.queue_edit_in_flight {
        s.toast("Wait for the current queue command to finish.");
        return;
    }
    if queue.is_empty() || index >= queue.len() {
        return;
    }
    if s.desktop_enabled || s.desktop_capture.is_some() {
        stop_desktop_capture(s);
    }
    if s.server.is_none() {
        s.toast("Local media server is not running. Restart Rustonos.");
        return;
    }
    if let Some(server) = s.server.as_ref() {
        server.register(&queue);
    }
    let Some(urls) = media_urls(s, &queue) else {
        return;
    };
    let track = queue[index].clone();
    let speaker_room = s.active_speaker().map(|sp| sp.room.as_str()).unwrap_or("?");
    if queue.len() == 1 {
        logging::push(format!("Play on {speaker_room}: {}", track.title));
    } else {
        logging::push(format!(
            "Play queue on {speaker_room}: {} ({} track(s))",
            track.title,
            queue.len()
        ));
    }

    // Optimistic UI; the next status poll confirms it.
    s.playback_generation = s.playback_generation.wrapping_add(1);
    s.track_menu = None;
    s.queue_mirror_valid = true;
    s.external_change_streak = 0;
    s.queue = queue.clone();
    s.current = Some(index);
    s.now_track = Some(track.clone());
    s.playback = Playback {
        state: "PLAYING".into(),
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: track.album.clone(),
        position: 0,
        duration: track.secs,
        volume: s.volume,
        track_no: (index + 1) as u32,
        rustonos_track_id: Some(track.id),
        transport: TransportKind::SonosQueue,
    };
    s.seek_preview = None;
    s.position_synced_at = s.frame;
    s.tab = Tab::NowPlaying;
    let mut art_tracks = vec![track.clone()];
    art_tracks.extend(
        queue
            .iter()
            .skip(index.saturating_sub(2))
            .take(6)
            .cloned(),
    );
    art_tracks.extend(queue.iter().take(8).cloned());
    s.request_covers(&art_tracks);
    remember_last_track(s, track.id);

    let to_send = queue.clone();
    let generation = s.playback_generation;
    run_command_with_generation(s, "play", Some(generation), move |speaker| {
        sonos::play_queue(&speaker, &to_send, &urls, index)
    });
}

/// Most tracks sent to Sonos in one go: every queue entry is one SOAP round trip.
const MAX_QUEUE: usize = 150;

/// Starts a real one-track Sonos queue for the selected library track without queuing the visible
/// library or a window of tracks around it.
pub fn play_from_library(s: &mut State, track_index: usize) {
    let Some(track) = s.library.get(track_index).cloned() else {
        return;
    };
    play_queue(s, vec![track], 0);
}

/// Fetches album art for the library rows currently in view.
pub fn request_visible_covers(s: &mut State, range: std::ops::Range<usize>) {
    let tracks: Vec<Track> = range
        .filter_map(|i| {
            s.visible
                .get(i)
                .and_then(|&library_index| s.library.get(library_index).cloned())
        })
        .collect();
    s.request_covers(&tracks);
}

/// Fetches album art for the queue rows currently in view.
pub fn request_queue_covers(s: &mut State, range: std::ops::Range<usize>) {
    let tracks: Vec<Track> = range
        .filter_map(|i| s.queue.get(i).cloned())
        .collect();
    s.request_covers(&tracks);
}

/// Shuffles the whole library (or asks Navidrome for random songs across its catalogue) and plays
/// up to one Sonos queue worth of tracks.
pub fn play_random(s: &mut State, tx: &mut Tx) {
    if s.is_shutting_down() {
        return;
    }
    if s.random_loading {
        return;
    }
    if let Some(config) = s.nav_config.clone() {
        s.random_loading = true;
        s.nav_random
            .request(config, |config| navidrome::fetch_random(&config, MAX_QUEUE));
        tx.request_poll();
        return;
    }
    play_random_library(s);
}

fn play_random_library(s: &mut State) {
    let mut tracks = s.library.clone();
    if tracks.is_empty() {
        s.toast("The library is empty.");
        return;
    }
    shuffle(&mut tracks);
    tracks.truncate(MAX_QUEUE);
    play_queue(s, tracks, 0);
}

fn shuffle<T>(items: &mut [T]) {
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    if seed == 0 {
        seed = 0x9e37_79b9_7f4a_7c15;
    }
    for i in (1..items.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let j = (seed as usize) % (i + 1);
        items.swap(i, j);
    }
}

fn queue_after_play(queue: &[Track], current: usize, index: usize) -> (Vec<Track>, usize, bool) {
    if index == current {
        (queue.to_vec(), current, false)
    } else if index == 0 {
        (queue.to_vec(), 0, false)
    } else {
        let mut after = Vec::with_capacity(queue.len());
        after.push(queue[index].clone());
        for (i, track) in queue.iter().enumerate() {
            if i != index {
                after.push(track.clone());
            }
        }
        (after, 0, true)
    }
}

#[derive(Clone, Debug)]
struct QueueRowPlayPlan {
    speaker_id: String,
    generation: u64,
    selected_index: usize,
    selected: Track,
    current_track_id: u64,
    expected_track_no: u32,
    expected_length: u32,
    reorder: bool,
    after: Vec<Track>,
    current_after: usize,
}

fn plan_queue_row_play(s: &State, index: usize) -> Result<QueueRowPlayPlan, String> {
    if s.queue_edit_in_flight || s.pending > 0 {
        return Err("Wait for the current speaker command to finish.".into());
    }
    if s.desktop_enabled || s.desktop_capture.is_some() {
        return Err("Stop PC audio before changing the queue.".into());
    }
    if s.playback.transport != TransportKind::SonosQueue {
        return Err(
            "Queue playback is only available for the active Rustonos Sonos queue. Play a track from the library first."
                .into(),
        );
    }
    if !s.queue_mirror_valid {
        return Err("The speaker queue is not synchronized. Play a track from the library first.".into());
    }
    let (current_index, current_track) = owned_current(s).ok_or_else(|| {
        "The speaker queue is not synchronized. Play a track from the library first.".to_string()
    })?;
    if index >= s.queue.len() {
        return Err("This track is no longer in the queue.".into());
    }
    if s.playback.track_no == 0 || s.playback.track_no as usize != current_index + 1 {
        return Err("The speaker queue changed. Try again.".into());
    }
    let speaker = s
        .active_speaker()
        .ok_or_else(|| "Select a Sonos speaker first.".to_string())?;
    let selected = s.queue[index].clone();
    let (after, current_after, reorder) = queue_after_play(&s.queue, current_index, index);
    Ok(QueueRowPlayPlan {
        speaker_id: speaker.id.clone(),
        generation: s.playback_generation,
        selected_index: index,
        selected,
        current_track_id: current_track.id,
        expected_track_no: s.playback.track_no,
        expected_length: s.queue.len() as u32,
        reorder,
        after,
        current_after,
    })
}

fn apply_queue_row_play(s: &mut State, plan: QueueRowPlayPlan) {
    let room = s
        .active_speaker()
        .map(|speaker| speaker.room.clone())
        .unwrap_or_else(|| "?".into());
    s.playback_generation = s.playback_generation.wrapping_add(1);
    s.track_menu = None;
    s.queue_mirror_valid = true;
    s.external_change_streak = 0;
    s.queue = plan.after;
    s.current = Some(plan.current_after);
    let track = plan.selected;
    s.now_track = Some(track.clone());
    s.playback.state = "PLAYING".into();
    s.playback.title = track.title.clone();
    s.playback.artist = track.artist.clone();
    s.playback.album = track.album.clone();
    s.playback.position = 0;
    s.playback.duration = track.secs;
    s.playback.track_no = (plan.current_after + 1) as u32;
    s.playback.rustonos_track_id = Some(track.id);
    s.playback.transport = TransportKind::SonosQueue;
    s.seek_preview = None;
    s.position_synced_at = s.frame;
    s.tab = Tab::NowPlaying;
    s.request_covers(std::slice::from_ref(&track));
    remember_last_track(s, track.id);
    logging::push(format!("Play from queue on {room}: {}", track.title));
}

/// Moves a trusted queue row to the top when needed and starts it without rebuilding the queue.
pub fn play_from_queue(s: &mut State, index: usize) {
    if s.is_shutting_down() {
        return;
    }
    let plan = match plan_queue_row_play(s, index) {
        Ok(plan) => plan,
        Err(err) => {
            logging::push(format!("Queue play failed: {err}"));
            s.toast(err);
            return;
        }
    };
    let Some(speaker) = s.active_speaker().cloned() else {
        return;
    };
    let handle = s.handle.clone();
    let closing = Arc::clone(&s.close_requested);
    let update_closing = Arc::clone(&closing);
    let commands = Arc::clone(&s.commands);
    let worker_plan = plan.clone();
    s.status.cancel();
    s.commands.start();
    s.pending += 1;
    s.queue_edit_in_flight = true;
    s.queue_edit_generation = s.queue_edit_generation.wrapping_add(1);
    let edit_generation = s.queue_edit_generation;
    let spawned = task::spawn("play queued track", move || {
        let result = if closing.load(Ordering::Acquire) {
            Err(sonos::QueueEditError {
                message: "application is shutting down".into(),
                may_have_changed: false,
            })
        } else {
            sonos::play_queue_track(
                &speaker,
                worker_plan.current_track_id,
                worker_plan.expected_track_no,
                worker_plan.expected_length,
                worker_plan.selected_index,
                worker_plan.reorder,
                &closing,
            )
        };
        commands.finish();
        handle.update(move |s: &mut State, tx: &mut Tx| {
            if update_closing.load(Ordering::Acquire) {
                return;
            }
            s.pending = s.pending.saturating_sub(1);
            if s.queue_edit_generation == edit_generation {
                s.queue_edit_in_flight = false;
            }
            let current = s.active_speaker().map(|speaker| speaker.id.as_str())
                == Some(plan.speaker_id.as_str())
                && s.playback_generation == plan.generation;
            match result {
                Ok(()) if current => apply_queue_row_play(s, plan),
                Ok(_) => {}
                Err(err) => {
                    if current && err.may_have_changed {
                        s.queue_mirror_valid = false;
                        s.track_menu = None;
                    }
                    logging::push(format!("Sonos queue play failed: {}", err.message));
                    s.toast(format!("Queue: {}", short_error(&err.message)));
                }
            }
            s.last_request = -10.0;
            tx.request_poll();
        });
    });
    if let Err(err) = spawned {
        s.commands.finish();
        s.pending = s.pending.saturating_sub(1);
        s.queue_edit_in_flight = false;
        s.toast(format!("Could not start queue command: {err}"));
    }
}

fn restore_ready_to_rebind(playback: &Playback, restore: &Restore) -> bool {
    !playback.is_playing()
        && matches!(
            playback.transport,
            TransportKind::Direct | TransportKind::SonosQueue
        )
        && restore.needs_rebind
        && restore.status == RestoreStatus::Matching
}

pub fn toggle_play(s: &mut State) {
    if s.queue_edit_in_flight {
        s.toast("Wait for the current queue command to finish.");
        return;
    }
    let playing = s.playback.is_playing();
    let restored = restore_ready_to_rebind(&s.playback, &s.restore);
    if restored {
        let Some(track) = s.now_track.clone() else {
            s.toast("Sync the library or Navidrome before playing this track.");
            return;
        };
        play_queue(s, vec![track], 0);
        return;
    }
    if !playing
        && s.restore.status == RestoreStatus::Matching
        && s.now_track.is_none()
    {
        s.toast("Sync the library or Navidrome before playing this track.");
        return;
    }
    if !playing
        && s.now_track.is_none()
        && s.restore.last.is_some()
        && s.restore.status == RestoreStatus::Unknown
    {
        let waiting_for_active_speaker = s.restore.last.as_ref().is_some_and(|last| {
            s.active_speaker().is_some_and(|speaker| speaker.id == last.speaker_id)
        });
        if waiting_for_active_speaker {
            s.toast("Waiting for the speaker status before playing.");
            return;
        }
    }
    let elapsed = elapsed_precise(s).floor() as u32;
    s.playback.position = elapsed;
    s.position_synced_at = s.frame;
    s.playback.state = if playing {
        "PAUSED_PLAYBACK".into()
    } else {
        "PLAYING".into()
    };
    run_command(s, if playing { "pause" } else { "play" }, move |speaker| {
        if playing {
            sonos::pause(&speaker)
        } else {
            sonos::play(&speaker)
        }
    });
}

fn adopt_optimistic_track(s: &mut State, index: usize) {
    let Some(track) = s.queue.get(index).cloned() else {
        return;
    };
    let changed = s.current != Some(index) || s.now_track.as_ref() != Some(&track);
    s.current = Some(index);
    s.now_track = Some(track.clone());
    s.playback.title = track.title.clone();
    s.playback.artist = track.artist.clone();
    s.playback.album = track.album.clone();
    s.playback.duration = track.secs;
    s.playback.position = 0;
    s.playback.track_no = (index + 1) as u32;
    s.playback.rustonos_track_id = Some(track.id);
    s.playback.transport = TransportKind::SonosQueue;
    s.seek_preview = None;
    s.position_synced_at = s.frame;
    if changed {
        s.request_covers(std::slice::from_ref(&track));
        remember_last_track(s, track.id);
    }
}

pub fn next_track(s: &mut State) {
    if s.desktop_enabled || s.queue_edit_in_flight {
        return;
    }
    if let Some(i) = s.current {
        if i + 1 < s.queue.len() {
            adopt_optimistic_track(s, i + 1);
        }
    }
    run_command(s, "next", |speaker| sonos::next(&speaker));
}

pub fn previous_track(s: &mut State) {
    if s.desktop_enabled || s.queue_edit_in_flight {
        return;
    }
    if let Some(i) = s.current {
        if i > 0 {
            adopt_optimistic_track(s, i - 1);
        }
    }
    run_command(s, "previous", |speaker| sonos::previous(&speaker));
}

pub fn preview_seek(s: &mut State, secs: u32) {
    s.seek_preview = Some(secs);
    s.playback.position = secs;
    s.position_synced_at = s.frame;
}

pub fn seek_to(s: &mut State, secs: u32) {
    if s.queue_edit_in_flight {
        return;
    }
    s.playback.position = secs;
    s.seek_preview = None;
    s.position_synced_at = s.frame;
    run_command(s, "seek", move |speaker| {
        sonos::seek_seconds(&speaker, secs)
    });
}

pub fn nudge_seek(s: &mut State, delta: i32) {
    let duration = current_duration(s);
    if duration == 0 {
        return;
    }
    let current = elapsed_precise(s).floor() as i64;
    let target = (current + i64::from(delta)).clamp(0, i64::from(duration)) as u32;
    seek_to(s, target);
}

pub fn clear_queue(s: &mut State) {
    if s.queue_edit_in_flight {
        s.toast("Wait for the current queue command to finish.");
        return;
    }
    s.playback_generation = s.playback_generation.wrapping_add(1);
    s.track_menu = None;
    s.queue_mirror_valid = false;
    s.external_change_streak = 0;
    stop_desktop_capture(s);
    s.restore = Restore::default();
    write_last_track(&mut prefs(), None);
    s.queue.clear();
    s.current = None;
    s.now_track = None;
    s.seek_preview = None;
    s.position_synced_at = s.frame;
    s.playback = Playback {
        volume: s.playback.volume,
        ..Playback::default()
    };
    run_command(s, "clear queue", |speaker| {
        let _ = sonos::av_clear(&speaker);
        sonos::stop(&speaker)
    });
}

/// Clears the in-app Logs page.
pub fn clear_logs(s: &mut State, tx: &mut Tx) {
    logging::clear();
    logging::push("Logs cleared");
    s.logs = logging::snapshot();
    s.log_version = logging::version();
    tx.request_poll();
}

// ---------------------------------------------------------------------------
// PC audio (Windows system loopback streamed to the speaker)
// ---------------------------------------------------------------------------

/// Sidebar checkbox: play this PC's sound on the active Sonos instead of the library.
pub fn toggle_desktop_audio(s: &mut State, tx: &mut Tx) {
    if s.is_shutting_down() {
        return;
    }
    if s.desktop_enabled || s.desktop_capture.is_some() {
        stop_desktop_audio(s);
    } else {
        start_desktop_audio(s);
    }
    tx.request_poll();
}

fn start_desktop_audio(s: &mut State) {
    if s.is_shutting_down() || s.desktop_enabled {
        return;
    }
    if s.queue_edit_in_flight {
        s.toast("Wait for the current queue command to finish.");
        return;
    }
    let Some(speaker) = s.active_speaker().cloned() else {
        s.toast("Select a Sonos speaker first.");
        return;
    };
    let Some((stream, url)) = s
        .server
        .as_ref()
        .map(|server| (server.stream(), server.stream_url()))
    else {
        s.toast("Local media server is not running. Restart Rustonos.");
        return;
    };
    logging::push(format!("PC audio: starting on {} ({})", speaker.room, speaker.model));
    match desktop::Capture::start(stream) {
        Ok(capture) => {
            s.desktop_capture = Some(capture);
            s.desktop_enabled = true;
            s.playback_generation = s.playback_generation.wrapping_add(1);
            s.track_menu = None;
            s.queue_mirror_valid = false;
            s.queue.clear();
            s.current = None;
            s.now_track = None;
            s.seek_preview = None;
            s.playback = Playback {
                state: "PLAYING".into(),
                title: "Desktop audio".into(),
                artist: "This PC".into(),
                album: "Windows default output".into(),
                position: 0,
                duration: 0,
                volume: s.volume,
                track_no: 0,
                rustonos_track_id: None,
                transport: TransportKind::Direct,
            };
            s.position_synced_at = s.frame;
            logging::push(format!("PC audio stream URL: {url}"));
            send_desktop_stream(s, speaker, url);
        }
        Err(err) => {
            logging::push(format!("PC audio start failed: {err}"));
            s.desktop_enabled = false;
            s.toast(format!("PC audio: {}", short_error(&err)));
        }
    }
}

fn stop_desktop_audio(s: &mut State) {
    if !s.desktop_enabled && s.desktop_capture.is_none() {
        return;
    }
    stop_desktop_capture(s);
    s.seek_preview = None;
    s.position_synced_at = s.frame;
    s.playback = Playback {
        volume: s.playback.volume,
        ..Playback::default()
    };
    run_command(s, "stop PC audio", |speaker| sonos::stop(&speaker));
}

fn send_desktop_stream(s: &mut State, speaker: Speaker, url: String) {
    if s.is_shutting_down() {
        return;
    }
    let handle = s.handle.clone();
    let closing = Arc::clone(&s.close_requested);
    let update_closing = Arc::clone(&closing);
    let commands = Arc::clone(&s.commands);
    s.commands.start();
    s.pending += 1;
    let spawned = task::spawn("PC audio", move || {
        let result = if closing.load(Ordering::Acquire) {
            Ok(())
        } else {
            sonos::play_stream(&speaker, &url, &closing)
        };
        commands.finish();
        handle.update(move |s: &mut State, tx: &mut Tx| {
            if update_closing.load(Ordering::Acquire) {
                return;
            }
            s.pending = s.pending.saturating_sub(1);
            if let Err(err) = result {
                logging::push(format!("PC audio play_stream failed: {err}"));
                if s.desktop_enabled {
                    stop_desktop_capture(s);
                    s.playback = Playback {
                        volume: s.playback.volume,
                        ..Playback::default()
                    };
                    s.toast(format!("PC audio: {}", short_error(&err)));
                }
            } else {
                logging::push("PC audio: speaker accepted stream URI and Play");
            }
            s.last_request = -10.0;
            tx.request_poll();
        });
    });
    if let Err(err) = spawned {
        s.commands.finish();
        s.pending = s.pending.saturating_sub(1);
        if !s.is_shutting_down() {
            logging::push(format!("PC audio task failed: {err}"));
            stop_desktop_capture(s);
            s.toast(format!("Could not start PC audio: {err}"));
        }
    }
}

/// Sets volume locally while dragging. Call [`commit_volume`] when the drag ends.
pub fn drag_volume(s: &mut State, value: f32) {
    s.dragging_volume = true;
    s.volume = value.clamp(0.0, 1.0);
}

pub fn commit_volume(s: &mut State) {
    s.dragging_volume = false;
    let volume = s.volume.clamp(0.0, 1.0);
    s.playback.volume = volume;
    logging::push(format!("Sonos volume -> {:.0}%", volume * 100.0));
    run_command(s, "volume", move |speaker| {
        sonos::set_volume(&speaker, volume)
    });
}

pub fn nudge_volume(s: &mut State, delta: f32) {
    s.volume = (s.volume + delta).clamp(0.0, 1.0);
    commit_volume(s);
}

// ---------------------------------------------------------------------------
// Navidrome
// ---------------------------------------------------------------------------

const PREFS_APP: &str = "dev.rustonos.app";
const THEME_KEY: &str = "theme";

fn prefs() -> rune::prefs::Prefs {
    rune::prefs::Prefs::open(PREFS_APP)
}

fn saved_navidrome_config(s: &State) -> Option<navidrome::Config> {
    let config = navidrome::Config::new(&s.nav_url.text, &s.nav_user.text, &s.nav_password.text);
    config.is_complete().then_some(config)
}

const LAST_SPEAKER_KEY: &str = "last_speaker_id";
const LAST_TRACK_KEY: &str = "last_track_id";

fn read_last_track(prefs: &rune::prefs::Prefs) -> Option<LastTrack> {
    let speaker_id = prefs.get::<String>(LAST_SPEAKER_KEY)?;
    let track_id = prefs.get::<String>(LAST_TRACK_KEY)?.parse().ok()?;
    (!speaker_id.is_empty()).then_some(LastTrack {
        speaker_id,
        track_id,
    })
}

fn write_last_track(prefs: &mut rune::prefs::Prefs, last: Option<&LastTrack>) {
    let track = last.map(|last| last.track_id.to_string());
    let result = match (last, track.as_deref()) {
        (Some(last), Some(track)) => prefs
            .set(LAST_SPEAKER_KEY, &last.speaker_id)
            .and_then(|_| prefs.set(LAST_TRACK_KEY, track)),
        _ => prefs
            .remove(LAST_SPEAKER_KEY)
            .and_then(|_| prefs.remove(LAST_TRACK_KEY)),
    };
    if let Err(err) = result {
        logging::push(format!("Could not save last track: {err}"));
    }
}

fn remember_last_track(s: &mut State, track_id: u64) {
    let Some(speaker_id) = s.active_speaker().map(|speaker| speaker.id.clone()) else {
        return;
    };
    let last = LastTrack {
        speaker_id,
        track_id,
    };
    if s.restore.last.as_ref() != Some(&last) {
        write_last_track(&mut prefs(), Some(&last));
    }
    s.restore.last = Some(last);
    s.restore.status = RestoreStatus::Unknown;
    s.restore.needs_rebind = false;
}

fn read_theme_pref(prefs: &rune::prefs::Prefs) -> ThemeChoice {
    let Some(value) = prefs.get::<String>(THEME_KEY) else {
        return ThemeChoice::System;
    };
    ThemeChoice::from_key(&value).unwrap_or_else(|| {
        logging::push(format!(
            "Unknown theme preference {value:?}; using System."
        ));
        ThemeChoice::System
    })
}

fn write_theme_pref(
    prefs: &mut rune::prefs::Prefs,
    choice: ThemeChoice,
) -> Result<(), rune::prefs::PrefsError> {
    prefs.set(THEME_KEY, choice.key())
}

fn load_prefs(s: &mut State) {
    let prefs = prefs();
    s.restore.last = read_last_track(&prefs);
    s.theme = read_theme_pref(&prefs);
    if let Some(value) = prefs.get::<String>("navidrome_url") {
        s.nav_url.text = value;
    }
    if let Some(value) = prefs.get::<String>("navidrome_user") {
        s.nav_user.text = value;
    }
    if let Some(value) = prefs.get::<String>("navidrome_password") {
        s.nav_password.text = value;
    }
    s.network_interface = prefs
        .get::<String>("network_interface")
        .filter(|name| !name.is_empty());
}

fn save_theme_pref(s: &State) {
    let mut prefs = prefs();
    if let Err(err) = write_theme_pref(&mut prefs, s.theme) {
        logging::push(format!("Could not save theme preference: {err}"));
    }
}

fn save_navidrome_prefs(s: &State) {
    let mut prefs = prefs();
    if let Err(err) = prefs.set("navidrome_url", &s.nav_url.text) {
        logging::push(format!("Could not save Navidrome URL: {err}"));
    }
    if let Err(err) = prefs.set("navidrome_user", &s.nav_user.text) {
        logging::push(format!("Could not save Navidrome username: {err}"));
    }
    if let Err(err) = prefs.set("navidrome_password", &s.nav_password.text) {
        logging::push(format!("Could not save Navidrome password: {err}"));
    }
}

fn save_network_pref(s: &State) {
    let mut prefs = prefs();
    let result = match s.network_interface.as_deref() {
        Some(name) => prefs.set("network_interface", name),
        None => prefs.remove("network_interface"),
    };
    if let Err(err) = result {
        logging::push(format!("Could not save network card preference: {err}"));
    }
}

fn begin_navidrome_scan(s: &mut State) {
    if s.is_shutting_down() {
        return;
    }
    let Some(config) = saved_navidrome_config(s) else {
        s.toast("Enter the Navidrome server URL, username and password.");
        return;
    };
    if s.nav_loading {
        return;
    }
    let changed = s.nav_config.as_ref() != Some(&config);
    s.nav_config = Some(config.clone());
    if changed {
        s.covers.clear();
        s.cover_pending.clear();
        s.library.retain(|track| track.remote_url.is_none());
        s.rebuild_visible();
    }
    s.cover_failed.clear();
    s.nav_loading = true;
    s.nav_error = None;
    logging::push(format!(
        "Navidrome: loading library from {} as {}",
        config.server, config.user
    ));
    s.nav_scan
        .request(config, |config| navidrome::fetch_all(&config));
}

/// Syncs the whole Navidrome library into the local library.
pub fn connect_navidrome(s: &mut State, tx: &mut Tx) {
    if saved_navidrome_config(s).is_none() {
        s.toast("Enter the Navidrome server URL, username and password.");
        return;
    }
    if s.nav_loading {
        return;
    }
    save_navidrome_prefs(s);
    begin_navidrome_scan(s);
    tx.request_poll();
}

// ---------------------------------------------------------------------------
// Adding music
// ---------------------------------------------------------------------------

const AUDIO_FILTER: &[&str] = &[
    "mp3", "flac", "m4a", "aac", "wav", "aiff", "aif", "ogg", "oga", "opus", "wma",
];

pub fn add_music_dialog(_s: &mut State, tx: &mut Tx) {
    let options = FileDialogOptions {
        title: "Add music to Rustonos".into(),
        ..Default::default()
    }
    .filter("Audio files", AUDIO_FILTER);
    tx.open_files(options, |s: &mut State, result, _tx| match result {
        Ok(Some(paths)) => import_paths(s, paths),
        Ok(None) => {}
        Err(err) => s.toast(format!("File dialog: {err}")),
    });
}

/// Reads tags and adds audio files (or folders) to the library.
pub fn import_paths(s: &mut State, paths: Vec<PathBuf>) {
    if s.is_shutting_down() || paths.is_empty() || s.importing {
        return;
    }
    s.importing = true;
    let handle = s.handle.clone();
    let closing = Arc::clone(&s.close_requested);
    let spawned = task::spawn("import music", move || {
        let found = library::tracks_from_paths(paths);
        handle.update(move |s: &mut State, tx: &mut Tx| {
            if closing.load(Ordering::Acquire) {
                return;
            }
            s.importing = false;
            if let Some(server) = &s.server {
                server.register(&found);
            }
            let mut added = 0usize;
            for track in found {
                if !s.library.iter().any(|t| t.id == track.id) {
                    s.library.push(track);
                    added += 1;
                }
            }
            library::sort(&mut s.library);
            s.rebuild_visible();
            if added == 0 {
                s.toast("No new tracks found in that selection.");
            } else if added == 1 {
                s.toast("Added 1 track to the library.");
            } else {
                s.toast(format!("Added {added} tracks to the library."));
            }
            tx.request_poll();
        });
    });
    if let Err(err) = spawned {
        s.importing = false;
        s.toast(format!("Could not import: {err}"));
    }
}

// ---------------------------------------------------------------------------
// Display helpers
// ---------------------------------------------------------------------------

/// Duration to show for the current track (local metadata wins when available).
pub fn current_duration(s: &State) -> u32 {
    if let Some(track) = &s.now_track {
        if track.secs > 0 {
            return track.secs;
        }
    }
    s.playback.duration
}

/// Elapsed time including local interpolation since the last 1 Hz status sample.
fn elapsed_precise(s: &State) -> f32 {
    if let Some(preview) = s.seek_preview {
        return preview as f32;
    }
    let base = s.playback.position as f32;
    if !s.playback.is_playing() || s.desktop_enabled {
        return base;
    }
    let delta = (s.frame - s.position_synced_at).max(0.0) as f32;
    let elapsed = base + delta;
    let duration = current_duration(s);
    if duration > 0 {
        elapsed.min(duration as f32)
    } else {
        elapsed
    }
}

/// What the Now Playing screen should show: our own queue metadata when we started the
/// track, otherwise whatever the speaker reported.
pub struct Showing {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: u32,
    pub elapsed: f32,
    pub from_queue: bool,
    pub live: bool,
    pub cover_id: Option<String>,
}

pub fn now_showing(s: &State) -> Option<Showing> {
    if s.desktop_enabled {
        return Some(Showing {
            title: "Desktop audio".into(),
            artist: "This PC".into(),
            album: "Windows default output".into(),
            duration: 0,
            elapsed: 0.0,
            from_queue: false,
            live: true,
            cover_id: None,
        });
    }
    if let Some(track) = &s.now_track {
        let duration = if track.secs > 0 {
            track.secs
        } else {
            s.playback.duration
        };
        return Some(Showing {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            duration,
            elapsed: elapsed_precise(s),
            from_queue: true,
            live: false,
            cover_id: track.cover_id.clone(),
        });
    }
    if s.playback.has_track() {
        let duration = s.playback.duration;
        return Some(Showing {
            title: s.playback.title.clone(),
            artist: s.playback.artist.clone(),
            album: s.playback.album.clone(),
            duration,
            elapsed: elapsed_precise(s),
            from_queue: false,
            live: false,
            cover_id: None,
        });
    }
    None
}

pub fn status_line(s: &State) -> String {
    let Some(speaker) = s.active_speaker() else {
        return if s.scanning {
            "Searching for speakers…".into()
        } else {
            "No speaker connected".into()
        };
    };
    if s.desktop_enabled {
        match s.playback.state.as_str() {
            "PLAYING" => format!("Streaming PC audio to {}", speaker.model),
            "PAUSED_PLAYBACK" => format!("PC audio paused on {}", speaker.model),
            "TRANSITIONING" => format!("Waiting for {} to play PC audio", speaker.model),
            other if !other.is_empty() => format!("PC audio on {}: {other}", speaker.model),
            _ => format!("PC audio on {}", speaker.model),
        }
    } else if s.playback.is_playing() {
        format!("Playing on {}", speaker.model)
    } else if s.playback.state == "PAUSED_PLAYBACK" {
        format!("Paused on {}", speaker.model)
    } else if s.playback.state == "TRANSITIONING" {
        format!("Buffering on {}", speaker.model)
    } else {
        format!("Ready on {}", speaker.model)
    }
}

// ---------------------------------------------------------------------------
// Headless snapshot fixtures
// ---------------------------------------------------------------------------

impl State {
    /// Fills the state with believable local data for `--scene` snapshots.
    pub fn load_demo(&mut self, kind: &str) {
        self.demo = true;
        self.scanning = false;
        self.library_loading = false;
        self.speakers = vec![
            Speaker {
                id: "uuid:RINCON_000E58A9B7A401400".into(),
                room: "Living Room".into(),
                model: "Sonos One".into(),
                av_control: String::new(),
                rc_control: String::new(),
            },
            Speaker {
                id: "uuid:RINCON_000E58A9B7A402500".into(),
                room: "Kitchen".into(),
                model: "Sonos Era 100".into(),
                av_control: String::new(),
                rc_control: String::new(),
            },
            Speaker {
                id: "uuid:RINCON_000E58A9B7A403600".into(),
                room: "Studio".into(),
                model: "Sonos Five".into(),
                av_control: String::new(),
                rc_control: String::new(),
            },
        ];

        let rows: [(&str, &str, &str, u32, &str); 9] = [
            (
                "Midnight City",
                "M83",
                "Hurry Up, We're Dreaming",
                243,
                "mp3",
            ),
            ("Weightless", "Marconi Union", "Weightless", 483, "flac"),
            ("Teardrop", "Massive Attack", "Mezzanine", 330, "flac"),
            ("Nightcall", "Kavinsky", "OutRun", 258, "mp3"),
            ("A Walk", "Tycho", "Dive", 316, "m4a"),
            ("Intro", "The xx", "xx", 128, "flac"),
            ("Sunset Lover", "Petit Biscuit", "Presence", 238, "mp3"),
            ("Awake", "Tycho", "Awake", 283, "flac"),
            (
                "Strobe",
                "Deadmau5",
                "For Lack of a Better Name",
                637,
                "wav",
            ),
        ];
        self.library = rows
            .iter()
            .enumerate()
            .map(|(i, &(title, artist, album, secs, ext))| Track {
                id: hash_str(title) ^ (i as u64),
                path: PathBuf::from(format!("/Music/{artist}/{album}/{title}.{ext}")),
                title: title.into(),
                artist: artist.into(),
                album: album.into(),
                secs,
                ext: ext.into(),
                cover_id: None,
                remote_url: None,
                added_at: 1_700_000_000 + ((rows.len() - i) as u64) * 86_400,
            })
            .collect();

        let queue: Vec<Track> = self.library.iter().take(6).cloned().collect();
        let current = 1usize;
        let track = queue[current].clone();
        self.queue = queue;
        self.current = Some(current);
        self.now_track = Some(track.clone());
        self.volume = 0.42;
        self.playback = Playback {
            state: "PLAYING".into(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            position: 74,
            duration: track.secs,
            volume: 0.42,
            track_no: (current + 1) as u32,
            rustonos_track_id: Some(track.id),
            transport: TransportKind::SonosQueue,
        };
        self.queue_mirror_valid = true;

        match kind {
            "library" => self.tab = Tab::Library,
            "library-menu" => {
                self.tab = Tab::Library;
                let track = self.library[0].clone();
                self.queue = vec![track.clone()];
                self.current = Some(0);
                self.now_track = Some(track.clone());
                self.playback = Playback {
                    state: "PAUSED_PLAYBACK".into(),
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    album: track.album.clone(),
                    position: 74,
                    duration: track.secs,
                    volume: self.volume,
                    track_no: 1,
                    rustonos_track_id: Some(track.id),
                    transport: TransportKind::SonosQueue,
                };
                self.track_menu = Some(TrackContextMenu {
                    track_id: self.library[2].id,
                    point: PointerPress { x: 650.0, y: 300.0 },
                    speaker_id: self.speakers[0].id.clone(),
                    generation: self.playback_generation,
                });
            }
            "desktop" => {
                self.tab = Tab::NowPlaying;
                self.desktop_enabled = true;
                self.queue.clear();
                self.current = None;
                self.now_track = None;
                self.playback = Playback {
                    state: "PLAYING".into(),
                    title: "Desktop audio".into(),
                    artist: "This PC".into(),
                    album: "Windows default output".into(),
                    position: 0,
                    duration: 0,
                    volume: 0.42,
                    track_no: 0,
                    rustonos_track_id: None,
                    transport: TransportKind::Direct,
                };
            }
            "logs" => {
                self.tab = Tab::Logs;
                self.logs = vec![
                    "12:00:00 UTC Rustonos started".into(),
                    "12:00:01 UTC Discovered 1 Sonos speaker(s)".into(),
                    "12:00:01 UTC Selected speaker: Living Room (Sonos One)".into(),
                    "12:00:02 UTC Library scan: 9 track(s)".into(),
                    "12:00:06 UTC PC audio: starting on Living Room (Sonos One)".into(),
                    "12:00:06 UTC WASAPI loopback capture started: 48000 Hz, 2 ch, 32-bit, float=true".into(),
                    "12:00:06 UTC PC audio stream URL: http://192.168.50.10:49152/stream.wav".into(),
                    "12:00:06 UTC PC audio: speaker accepted stream URI and Play".into(),
                    "12:00:07 UTC Stream connection from 192.168.50.42: GET /stream.wav (HTTP/1.1)".into(),
                    "12:00:07 UTC Stream: sent audio/wav to 192.168.50.42".into(),
                ];
            }
            "paused" => {
                self.tab = Tab::NowPlaying;
                self.playback.state = "PAUSED_PLAYBACK".into();
                self.playback.position = 131;
            }
            "search-empty" => {
                self.tab = Tab::Library;
                self.query.text = "zzz".into();
            }
            "library-empty" => {
                self.tab = Tab::Library;
                self.library.clear();
                self.queue.clear();
                self.current = None;
                self.now_track = None;
                self.playback = Playback::default();
            }
            "empty" => {
                self.tab = Tab::NowPlaying;
                self.active = Some(0);
                self.queue.clear();
                self.current = None;
                self.now_track = None;
                self.playback = Playback {
                    volume: 0.42,
                    ..Playback::default()
                };
            }
            "no-speakers" => {
                self.tab = Tab::NowPlaying;
                self.active = None;
                self.speakers.clear();
                self.queue.clear();
                self.current = None;
                self.now_track = None;
                self.playback = Playback::default();
            }
            _ => self.tab = Tab::NowPlaying,
        }
        if kind != "no-speakers" {
            self.active = Some(0);
        }
        if kind == "toast" {
            self.toast = Some(("Added 12 tracks to the library.".into(), 0.0));
        }
        if kind == "importing" {
            self.tab = Tab::Library;
            self.importing = true;
        }
        if kind == "drop" {
            self.drop_hover = true;
        }
        if kind == "settings"
            || kind == "settings-theme"
            || kind == "settings-about"
            || kind == "settings-navidrome"
            || kind == "navidrome"
        {
            self.settings_open = true;
            self.settings_tab = match kind {
                "settings-theme" => SettingsTab::Theme,
                "settings-about" => SettingsTab::About,
                "settings-navidrome" | "navidrome" => SettingsTab::Navidrome,
                _ => SettingsTab::Network,
            };
            if matches!(kind, "settings-navidrome" | "navidrome") {
                self.nav_url.text = "http://192.168.1.10:4533".into();
                self.nav_user.text = "alice".into();
                self.nav_password.text = "secret".into();
            }
            self.interfaces = vec![
                network::Interface {
                    name: "vEthernet (Default Switch)".into(),
                    ip: Ipv4Addr::new(192, 168, 112, 1),
                },
                network::Interface {
                    name: "vEthernet (NatDev)".into(),
                    ip: Ipv4Addr::new(192, 168, 50, 1),
                },
                network::Interface {
                    name: "Ethernet".into(),
                    ip: Ipv4Addr::new(192, 168, 68, 66),
                },
            ];
            self.network_interface = Some("Ethernet".into());
            self.network = network::choose(&self.interfaces, self.network_interface.as_deref());
        }
        self.rebuild_visible();
    }
}

/// App-level shortcuts for keys no focused control claimed.
pub fn on_key(s: &mut State, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if ev.is_command('1') {
        s.tab = Tab::NowPlaying;
        tx.instant();
        return true;
    }
    if ev.is_command('2') {
        s.tab = Tab::Library;
        tx.instant();
        return true;
    }
    if ev.is_command('3') {
        s.tab = Tab::Logs;
        tx.instant();
        return true;
    }
    if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt {
        if let rune::Key::Text(t) = &ev.key {
            if t == " " {
                if s.active_speaker().is_some() {
                    toggle_play(s);
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn last_track() -> LastTrack {
        LastTrack {
            speaker_id: "uuid:RINCON_TEST".into(),
            track_id: 42,
        }
    }

    fn playback(track_id: Option<u64>) -> Playback {
        Playback {
            rustonos_track_id: track_id,
            ..Playback::default()
        }
    }

    fn navidrome_track() -> Track {
        Track {
            id: 42,
            path: "navidrome:song-42".into(),
            title: "Fresh title".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            secs: 181,
            ext: "flac".into(),
            cover_id: Some("cover-42".into()),
            remote_url: Some("https://navidrome.test/rest/stream?song-42".into()),
            added_at: 0,
        }
    }

    fn track(id: u64) -> Track {
        Track {
            id,
            path: format!("{id}.mp3").into(),
            title: format!("Track {id}"),
            artist: "Artist".into(),
            album: "Album".into(),
            secs: 180,
            ext: "mp3".into(),
            cover_id: None,
            remote_url: None,
            added_at: 0,
        }
    }

    fn active_playback(track_id: u64, track_no: u32, transport: TransportKind) -> Playback {
        Playback {
            state: "PLAYING".into(),
            position: 42,
            track_no,
            rustonos_track_id: Some(track_id),
            transport,
            ..Playback::default()
        }
    }

    #[test]
    fn queue_plan_appends_or_inserts_after_current_without_moving_it() {
        let queue = vec![track(1), track(2), track(3)];
        let playback = active_playback(2, 2, TransportKind::SonosQueue);

        let (_, appended, current, first) = build_queue_plan(
            &queue,
            Some((1, track(2))),
            &playback,
            track(4),
            QueueAction::End,
        )
        .unwrap();
        assert_eq!(appended.iter().map(|track| track.id).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(current, Some(1));
        assert_eq!(first, 4);

        let (_, next, current, first) = build_queue_plan(
            &queue,
            Some((1, track(2))),
            &playback,
            track(4),
            QueueAction::Next,
        )
        .unwrap();
        assert_eq!(next.iter().map(|track| track.id).collect::<Vec<_>>(), [1, 2, 4, 3]);
        assert_eq!(current, Some(1));
        assert_eq!(first, 3);
        assert_eq!(playback.position, 42);
    }

    #[test]
    fn direct_and_external_playback_disable_queue_edits() {
        let playback = active_playback(1, 1, TransportKind::Direct);

        for action in [QueueAction::End, QueueAction::Next] {
            let error = build_queue_plan(
                &[track(1)],
                Some((0, track(1))),
                &playback,
                track(2),
                action,
            )
            .unwrap_err();
            assert!(error.contains("direct playback"), "{error}");
        }

        let stopped_direct = Playback {
            state: "STOPPED".into(),
            track_no: 1,
            rustonos_track_id: Some(1),
            transport: TransportKind::Direct,
            ..Playback::default()
        };
        assert!(build_queue_plan(&[], None, &stopped_direct, track(2), QueueAction::End).is_err());
    }

    #[test]
    fn empty_idle_plan_starts_a_real_one_track_queue() {
        for playback in [
            Playback {
                transport: TransportKind::Direct,
                ..Playback::default()
            },
            Playback {
                state: "STOPPED".into(),
                transport: TransportKind::Direct,
                ..Playback::default()
            },
        ] {
            let (kind, queue, current, first) = build_queue_plan(
                &[],
                None,
                &playback,
                track(2),
                QueueAction::Next,
            )
            .unwrap();
            assert_eq!(kind, QueuePlanKind::Empty);
            assert_eq!(queue, vec![track(2)]);
            assert_eq!(current, Some(0));
            assert_eq!(first, 1);
        }
    }

    #[test]
    fn stopped_sonos_queue_plan_uses_the_existing_queue() {
        let playback = Playback {
            state: "STOPPED".into(),
            track_no: 1,
            rustonos_track_id: Some(1),
            transport: TransportKind::SonosQueue,
            ..Playback::default()
        };
        let (kind, after, current, first) = build_queue_plan(
            &[track(1), track(2)],
            Some((0, track(1))),
            &playback,
            track(3),
            QueueAction::End,
        )
        .unwrap();
        assert_eq!(kind, QueuePlanKind::Existing);
        assert_eq!(after.iter().map(|track| track.id).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(current, Some(0));
        assert_eq!(first, 3);
    }

    #[test]
    fn menu_action_still_plans_after_track_menu_is_dismissed() {
        let context = QueueActionContext {
            track_id: 2,
            speaker_id: "uuid:RINCON_TEST".into(),
            generation: 5,
        };
        let plan = plan_queue_action_core(
            &context,
            Some("uuid:RINCON_TEST"),
            5,
            &[track(1), track(2), track(3)],
            &[track(1)],
            Some((0, track(1))),
            &active_playback(1, 1, TransportKind::SonosQueue),
            QueueAction::End,
        )
        .unwrap();
        assert_eq!(plan.selected.id, 2);
        assert_eq!(plan.kind, QueuePlanKind::Existing);
        assert_eq!(plan.after.iter().map(|track| track.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(plan.expected_first, 2);
        assert_eq!(plan.expected_length, 2);

        let stale = plan_queue_action_core(
            &context,
            Some("uuid:RINCON_TEST"),
            6,
            &[track(1), track(2)],
            &[track(1)],
            Some((0, track(1))),
            &active_playback(1, 1, TransportKind::SonosQueue),
            QueueAction::End,
        )
        .unwrap_err();
        assert!(stale.contains("Open the track menu again"), "{stale}");
    }

    #[test]
    fn inconsistent_direct_status_invalidates_multi_track_mirror() {
        let multi = active_playback(1, 1, TransportKind::Direct);
        assert_eq!(
            reconcile_direct_mirror(&[track(1), track(2)], &multi),
            DirectMirrorOutcome::Invalidate
        );

        let one = active_playback(1, 1, TransportKind::Direct);
        assert_eq!(
            reconcile_direct_mirror(&[track(1)], &one),
            DirectMirrorOutcome::AdoptOneTrack
        );
    }

    #[test]
    fn queue_row_play_moves_to_top_and_handles_duplicates() {
        let mut second_copy = track(7);
        second_copy.title = "Second copy".into();
        let queue = vec![track(7), track(8), second_copy];
        let (after, current, reorder) = queue_after_play(&queue, 1, 2);
        assert!(reorder);
        assert_eq!(current, 0);
        assert_eq!(after[0].title, "Second copy");
        assert_eq!(after[1].title, "Track 7");
        assert_eq!(after[2].id, 8);

        let queue = vec![track(1), track(2), track(3)];
        let (after, current, reorder) = queue_after_play(&queue, 2, 2);
        assert!(!reorder);
        assert_eq!(current, 2);
        assert_eq!(after, queue);

        let (after, current, reorder) = queue_after_play(&queue, 1, 0);
        assert!(!reorder);
        assert_eq!(current, 0);
        assert_eq!(after, queue);
    }

    #[test]
    fn queue_plan_rejects_the_151st_track() {
        let queue: Vec<Track> = (1..=MAX_QUEUE as u64).map(track).collect();
        let playback = active_playback(1, 1, TransportKind::SonosQueue);

        let error = build_queue_plan(
            &queue,
            Some((0, track(1))),
            &playback,
            track(1000),
            QueueAction::End,
        )
        .unwrap_err();

        assert_eq!(error, "Queue is full (150 tracks).");
    }

    #[test]
    fn duplicate_track_ids_resolve_by_speaker_track_number() {
        let queue = vec![track(7), track(8), track(7)];
        let playback = active_playback(7, 3, TransportKind::SonosQueue);
        assert_eq!(queue_current_index(&queue, &playback), QueueCurrent::Found(2));

        let ambiguous = Playback {
            track_no: 0,
            ..playback
        };
        assert_eq!(queue_current_index(&queue, &ambiguous), QueueCurrent::Stale);
    }

    #[test]
    fn queue_current_matches_rewritten_metadata_without_a_parsed_track_id() {
        let queue = vec![track(7), track(8), track(9)];
        let mut playback = active_playback(8, 2, TransportKind::SonosQueue);
        playback.rustonos_track_id = None;
        playback.title = "Track 8".into();
        playback.artist = "Artist".into();
        playback.album = "Album".into();
        assert_eq!(queue_current_index(&queue, &playback), QueueCurrent::Found(1));

        playback.track_no = 0;
        assert_eq!(queue_current_index(&queue, &playback), QueueCurrent::Found(1));

        // A matching title is not enough if the artist contradicts the queue entry.
        playback.artist = "Someone else".into();
        assert_eq!(queue_current_index(&queue, &playback), QueueCurrent::Pending);
    }

    #[test]
    fn normal_next_is_not_an_external_playback_change() {
        let queue = vec![track(7), track(8), track(7)];
        let previous = active_playback(7, 1, TransportKind::SonosQueue);
        let next = active_playback(8, 2, TransportKind::SonosQueue);
        assert!(!playback_changed_externally(&queue, &previous, Some(7), &next));

        let duplicate = active_playback(7, 3, TransportKind::SonosQueue);
        assert!(!playback_changed_externally(&queue, &previous, Some(8), &duplicate));

        let external = active_playback(99, 2, TransportKind::SonosQueue);
        assert!(playback_changed_externally(&queue, &previous, Some(7), &external));
    }

    #[test]
    fn transitional_track_number_mismatch_is_not_an_external_change() {
        let queue = vec![track(7), track(8)];
        let previous = active_playback(7, 1, TransportKind::SonosQueue);

        // Track number advanced before the metadata did.
        let mut stale_metadata = active_playback(7, 2, TransportKind::SonosQueue);
        stale_metadata.title = "Track 7".into();
        stale_metadata.artist = "Artist".into();
        stale_metadata.album = "Album".into();
        assert!(!playback_changed_externally(&queue, &previous, Some(7), &stale_metadata));

        // Metadata survived while the URL id was rewritten to an unknown value.
        let mut rewritten = active_playback(999, 2, TransportKind::SonosQueue);
        rewritten.title = "Track 8".into();
        rewritten.artist = "Artist".into();
        rewritten.album = "Album".into();
        assert!(!playback_changed_externally(&queue, &previous, Some(7), &rewritten));
        assert_eq!(queue_current_index(&queue, &rewritten), QueueCurrent::Found(1));
    }

    #[test]
    fn restore_uses_fresh_track_after_status_and_library_arrive() {
        let mut restore = Restore {
            last: Some(last_track()),
            ..Restore::default()
        };
        let playback = playback(Some(42));
        assert_eq!(restore.track("uuid:RINCON_TEST", &playback, &[], true), None);

        restore.observe("uuid:RINCON_TEST", &playback);
        let tracks = [navidrome_track()];
        let restored = restore
            .track("uuid:RINCON_TEST", &playback, &tracks, true)
            .unwrap();
        assert_eq!(restored.remote_url, tracks[0].remote_url);
        assert_eq!(restored.cover_id, Some("cover-42".into()));
    }

    #[test]
    fn restore_accepts_library_before_status() {
        let mut restore = Restore {
            last: Some(last_track()),
            ..Restore::default()
        };
        let tracks = [navidrome_track()];
        let playback = playback(Some(42));
        assert_eq!(restore.track("uuid:RINCON_TEST", &playback, &tracks, true), None);

        restore.observe("uuid:RINCON_TEST", &playback);
        assert_eq!(
            restore.track("uuid:RINCON_TEST", &playback, &tracks, true),
            Some(&tracks[0])
        );
    }

    #[test]
    fn restore_rejects_wrong_speaker_and_external_source() {
        let mut restore = Restore {
            last: Some(last_track()),
            status: RestoreStatus::Matching,
            needs_rebind: true,
        };
        let tracks = [navidrome_track()];
        restore.observe("uuid:RINCON_OTHER", &playback(Some(42)));
        assert_eq!(
            restore.track("uuid:RINCON_OTHER", &playback(Some(42)), &tracks, true),
            None
        );
        assert_eq!(restore.status, RestoreStatus::External);
        assert!(!restore.needs_rebind);

        restore.observe("uuid:RINCON_TEST", &playback(None));
        assert_eq!(
            restore.track("uuid:RINCON_TEST", &playback(None), &tracks, true),
            None
        );
    }

    #[test]
    fn transitional_status_does_not_rearm_rebinding() {
        let mut restore = Restore {
            last: Some(last_track()),
            status: RestoreStatus::Matching,
            needs_rebind: false,
        };
        let tracks = [navidrome_track()];
        restore.observe("uuid:RINCON_TEST", &playback(None));
        assert_eq!(restore.status, RestoreStatus::Matching);
        assert!(!restore.needs_rebind);

        restore.observe("uuid:RINCON_TEST", &playback(Some(42)));
        assert!(!restore.needs_rebind);
        assert_eq!(
            restore.track("uuid:RINCON_TEST", &playback(Some(42)), &tracks, true),
            Some(&tracks[0])
        );
    }

    #[test]
    fn restore_exposes_only_last_track_without_complete_editable_queue() {
        let mut queue = vec![track(99)];
        let mut current = Some(0);
        let mut now_track = None;
        let mut mirror_valid = true;
        let mut needs_rebind = false;

        apply_restored_track(
            &mut queue,
            &mut current,
            &mut now_track,
            &mut mirror_valid,
            &mut needs_rebind,
            track(42),
        );

        assert!(queue.is_empty());
        assert_eq!(current, None);
        assert_eq!(now_track.unwrap().id, 42);
        assert!(!mirror_valid);
        assert!(needs_rebind);
    }

    #[test]
    fn restored_rebind_accepts_direct_and_sonos_queue_statuses() {
        let restore = Restore {
            last: Some(last_track()),
            status: RestoreStatus::Matching,
            needs_rebind: true,
        };
        for transport in [TransportKind::Direct, TransportKind::SonosQueue] {
            let playback = Playback {
                state: "PAUSED_PLAYBACK".into(),
                transport,
                ..Playback::default()
            };
            assert!(restore_ready_to_rebind(&playback, &restore));
        }
        let unknown = Playback {
            state: "PAUSED_PLAYBACK".into(),
            transport: TransportKind::Unknown,
            ..Playback::default()
        };
        assert!(!restore_ready_to_rebind(&unknown, &restore));
    }

    #[test]
    fn last_track_preferences_round_trip_and_clear() {
        let mut prefs = rune::prefs::Prefs::memory();
        let last = last_track();
        write_last_track(&mut prefs, Some(&last));
        assert_eq!(read_last_track(&prefs), Some(last));

        write_last_track(&mut prefs, None);
        assert_eq!(read_last_track(&prefs), None);
    }

    #[test]
    fn invalid_last_track_preferences_are_ignored() {
        let mut prefs = rune::prefs::Prefs::memory();
        prefs.set(LAST_SPEAKER_KEY, "uuid:RINCON_TEST").unwrap();
        prefs.set(LAST_TRACK_KEY, "not-a-number").unwrap();
        assert_eq!(read_last_track(&prefs), None);
    }

    #[test]
    fn theme_preference_round_trips_and_unknown_values_fall_back_to_system() {
        let mut prefs = rune::prefs::Prefs::memory();
        assert_eq!(read_theme_pref(&prefs), ThemeChoice::System);

        for choice in ThemeChoice::ALL {
            write_theme_pref(&mut prefs, choice).unwrap();
            assert_eq!(read_theme_pref(&prefs), choice);
        }

        prefs.set(THEME_KEY, "not-a-theme").unwrap();
        assert_eq!(read_theme_pref(&prefs), ThemeChoice::System);
    }

    #[test]
    fn command_tracker_waits_for_completion() {
        let tracker = Arc::new(CommandTracker::default());
        tracker.start();
        let worker_tracker = Arc::clone(&tracker);
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            worker_tracker.finish();
        });

        tracker.wait_for_idle(Duration::from_secs(1));

        assert!(tracker.is_idle());
        worker.join().unwrap();
    }
}
