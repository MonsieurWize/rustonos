//! Finds audio files on disk and reads their tags.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::model::{Track, hash_str};

pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "m4a", "aac", "wav", "aiff", "aif", "ogg", "oga", "opus", "wma",
];

const MAX_FILES: usize = 4_000;
const MAX_DEPTH: usize = 8;

pub fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// The user's Music folder, then the home folder, whichever exist.
pub fn default_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = dirs::audio_dir() {
        roots.push(dir);
    }
    if let Some(home) = dirs::home_dir() {
        let music = home.join("Music");
        if music.is_dir() && !roots.contains(&music) {
            roots.push(music);
        }
    }
    roots
}

/// Scans the default music folders. Safe to call off the UI thread.
pub fn scan_default() -> Vec<Track> {
    scan_roots(&default_roots())
}

pub fn scan_roots(roots: &[PathBuf]) -> Vec<Track> {
    let mut paths = Vec::new();
    for root in roots {
        walk(root, 0, &mut paths);
        if paths.len() >= MAX_FILES {
            break;
        }
    }
    tracks_from_paths(paths)
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_DEPTH || out.len() >= MAX_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_FILES {
            return;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        // Do not follow symlinks: a link back up the tree would loop the scan.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            walk(&path, depth + 1, out);
        } else if kind.is_file() && is_audio(&path) {
            out.push(path);
        }
    }
}

/// Expands dropped files and folders, reads tags and returns one deduplicated, sorted list.
pub fn tracks_from_paths(paths: Vec<PathBuf>) -> Vec<Track> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            walk(&path, 0, &mut files);
        } else if is_audio(&path) {
            files.push(path);
        }
    }
    let mut by_id: BTreeMap<u64, Track> = BTreeMap::new();
    for path in files {
        let track = track_from_path(&path);
        by_id.insert(track.id, track);
    }
    let mut tracks: Vec<Track> = by_id.into_values().collect();
    sort(&mut tracks);
    tracks
}

/// Sorts tracks by date added, most recent first.
pub fn sort(tracks: &mut [Track]) {
    tracks.sort_by(|a, b| {
        b.added_at
            .cmp(&a.added_at)
            .then(a.artist.to_lowercase().cmp(&b.artist.to_lowercase()))
            .then(a.album.to_lowercase().cmp(&b.album.to_lowercase()))
            .then(a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
}

fn file_added_at(path: &Path) -> u64 {
    let Ok(metadata) = std::fs::metadata(path) else {
        return 0;
    };
    metadata
        .created()
        .or_else(|_| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub fn track_from_path(path: &Path) -> Track {
    let id = hash_str(&path.to_string_lossy());
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled")
        .to_string();
    let (mut title, mut artist, mut album, mut secs) =
        (stem.clone(), String::new(), String::new(), 0);

    if let Some(meta) = read_tags(path) {
        if let Some(v) = meta.title {
            title = v;
        }
        if let Some(v) = meta.artist {
            artist = v;
        }
        if let Some(v) = meta.album {
            album = v;
        }
        secs = meta.secs;
    }

    if artist.is_empty() {
        if let Some((a, t)) = title.split_once(" - ") {
            artist = a.trim().to_string();
            title = t.trim().to_string();
        }
    }

    Track {
        id,
        path: path.to_path_buf(),
        title,
        artist,
        album,
        secs,
        ext,
        cover_id: None,
        remote_url: None,
        added_at: file_added_at(path),
    }
}

struct Tags {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    secs: u32,
}

fn read_tags(path: &Path) -> Option<Tags> {
    use lofty::file::TaggedFileExt;
    use lofty::prelude::AudioFile;
    use lofty::probe::Probe;
    use lofty::tag::Accessor;

    let tagged = Probe::open(path).ok()?.read().ok()?;
    let secs = tagged.properties().duration().as_secs() as u32;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    let clean = |s: Option<std::borrow::Cow<'_, str>>| {
        s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
    };
    Some(Tags {
        title: clean(tag.and_then(|t| t.title())),
        artist: clean(tag.and_then(|t| t.artist())),
        album: clean(tag.and_then(|t| t.album())),
        secs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: u64, added_at: u64) -> Track {
        Track {
            id,
            path: format!("{id}.mp3").into(),
            title: format!("Track {id}"),
            artist: "Artist".into(),
            album: "Album".into(),
            secs: 1,
            ext: "mp3".into(),
            cover_id: None,
            remote_url: None,
            added_at,
        }
    }

    #[test]
    fn sort_orders_most_recently_added_first() {
        let mut tracks = vec![track(1, 100), track(2, 300), track(3, 200)];
        sort(&mut tracks);
        assert_eq!(
            tracks.iter().map(|track| track.id).collect::<Vec<_>>(),
            [2, 3, 1]
        );
    }
}

/// MIME type the media server and Sonos should use for a file.
pub fn content_type(ext: &str) -> &'static str {
    match ext {
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "m4a" | "aac" => "audio/mp4",
        "wav" => "audio/wav",
        "aiff" | "aif" => "audio/aiff",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "wma" => "audio/x-ms-wma",
        _ => "application/octet-stream",
    }
}
