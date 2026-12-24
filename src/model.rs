//! Plain data shared by the Sonos client, the media server, the library and the view.

use std::path::PathBuf;

/// One discovered Sonos zone player.
#[derive(Clone, Debug, PartialEq)]
pub struct Speaker {
    /// Stable key (the UPnP UDN).
    pub id: String,
    pub room: String,
    pub model: String,
    pub av_control: String,
    pub rc_control: String,
}

/// One audio file in the library.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    /// Stable id, also used in the media server URL.
    pub id: u64,
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Duration in seconds, 0 when unknown.
    pub secs: u32,
    /// Lowercase extension without the dot (`mp3`, `flac`, …).
    pub ext: String,
    /// Navidrome cover art id, when this track comes from a Navidrome server.
    pub cover_id: Option<String>,
    /// Navidrome stream URL proxied by the local media server; `None` for local files.
    pub remote_url: Option<String>,
    /// Unix timestamp in seconds when this track was added (file creation/modification for local
    /// files, Navidrome `created` for remote tracks).
    pub added_at: u64,
}

impl Track {
    pub fn find(&self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        let hay = format!("{} {} {}", self.title, self.artist, self.album).to_lowercase();
        q.split_whitespace().all(|word| hay.contains(word))
    }

    pub fn clock(&self) -> String {
        clock(self.secs)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransportKind {
    #[default]
    Unknown,
    Direct,
    SonosQueue,
}

/// What the speaker reports about its transport.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Playback {
    /// UPnP transport state: `PLAYING`, `PAUSED_PLAYBACK`, `STOPPED`, …
    pub state: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Elapsed seconds.
    pub position: u32,
    /// Track duration in seconds.
    pub duration: u32,
    pub volume: f32,
    /// 1-based queue track number reported by the speaker, 0 when unknown.
    pub track_no: u32,
    pub rustonos_track_id: Option<u64>,
    pub transport: TransportKind,
}

impl Playback {
    pub fn is_playing(&self) -> bool {
        self.state == "PLAYING"
    }

    pub fn has_track(&self) -> bool {
        !self.title.is_empty() || self.duration > 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    NowPlaying,
    Library,
    Logs,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibraryTab {
    #[default]
    All,
    Local,
    Navidrome,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    Network,
    Theme,
    Navidrome,
    About,
}

/// `H:MM:SS` or `M:SS`.
pub fn clock(secs: u32) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Stable content hash for paths (used as the track id and for accent picks).
pub fn hash_str(s: &str) -> u64 {
    // FNV-1a: stable across builds and platforms.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
