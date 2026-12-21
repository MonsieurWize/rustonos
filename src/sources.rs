//! Online music sources: resolves YouTube links and searches through `yt-dlp`,
//! caching audio locally so the embedded media server can stream it to Sonos
//! with full byte-range seeking.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::library;
use crate::model::{Track, hash_str};

const MAX_PLAYLIST_ITEMS: &str = "25";
const PRINT_PREFIX: &str = "__RUSTONOS__";
const PRINT_TEMPLATE: &str =
    "after_move:__RUSTONOS__\t%(title)s\t%(artist,uploader)s\t%(album)s\t%(duration)s\t%(filepath)s";

/// Where tracks fetched from online sources are stored between launches.
pub fn cache_dir() -> Option<PathBuf> {
    let base = dirs::data_local_dir().or_else(dirs::cache_dir)?;
    Some(base.join("Rustonos").join("sources"))
}

/// How user input in the source bar should be handled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceQuery {
    /// A YouTube / YouTube Music link (single video or playlist).
    YouTube { target: String, playlist: bool },
    /// A free-text search sent to YouTube (`ytsearch1:...`).
    Search { target: String },
    /// A Spotify link (DRM prevents downloading/streaming directly to Sonos).
    Spotify,
    /// Empty or whitespace-only input.
    Empty,
}

/// Classifies a pasted URL or search query.
pub fn classify(input: &str) -> SourceQuery {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return SourceQuery::Empty;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("spotify:")
        || lower.contains("://open.spotify.com/")
        || lower.starts_with("open.spotify.com/")
    {
        return SourceQuery::Spotify;
    }
    if is_youtube_url(&lower) {
        let target = if lower.starts_with("http://") || lower.starts_with("https://") {
            trimmed.to_string()
        } else {
            format!("https://{trimmed}")
        };
        let playlist = lower.contains("list=") || lower.contains("/playlist");
        return SourceQuery::YouTube { target, playlist };
    }
    SourceQuery::Search {
        target: format!("ytsearch1:{trimmed}"),
    }
}

fn is_youtube_url(lower: &str) -> bool {
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(lower);
    let host = without_scheme.split('/').next().unwrap_or("");
    let host = host.split('?').next().unwrap_or(host);
    matches!(
        host,
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
    )
}

/// Builds the argument list passed to `yt-dlp`.
pub fn build_yt_dlp_args(query: &SourceQuery, out_dir: &Path) -> Option<Vec<String>> {
    let (target, playlist) = match query {
        SourceQuery::YouTube { target, playlist } => (target.as_str(), *playlist),
        SourceQuery::Search { target } => (target.as_str(), false),
        SourceQuery::Spotify | SourceQuery::Empty => return None,
    };
    let mut args: Vec<String> = vec![
        "--no-warnings".into(),
        "--no-progress".into(),
        "--no-simulate".into(),
        "--ignore-errors".into(),
        "--restrict-filenames".into(),
        "--no-overwrites".into(),
    ];
    if playlist {
        args.push("--yes-playlist".into());
        args.push("--playlist-end".into());
        args.push(MAX_PLAYLIST_ITEMS.into());
    } else {
        args.push("--no-playlist".into());
    }
    args.extend([
        "-f".into(),
        "bestaudio[ext=m4a]/bestaudio[ext=mp3]/bestaudio[ext=opus]/bestaudio[ext=ogg]/bestaudio"
            .into(),
        "-P".into(),
        out_dir.to_string_lossy().into_owned(),
        "-o".into(),
        "%(id)s.%(ext)s".into(),
        "--print".into(),
        PRINT_TEMPLATE.into(),
        "--".into(),
        target.into(),
    ]);
    Some(args)
}

/// Fetches audio for `input` using `yt-dlp` and returns the downloaded tracks.
/// Blocking: call off the UI thread.
pub fn fetch(input: &str) -> Result<Vec<Track>, String> {
    let query = classify(input);
    match &query {
        SourceQuery::Empty => return Err("Enter a YouTube URL or search query.".into()),
        SourceQuery::Spotify => {
            return Err(
                "Spotify streams are DRM-protected. Paste the artist and title to search YouTube instead."
                    .into(),
            );
        }
        SourceQuery::YouTube { .. } | SourceQuery::Search { .. } => {}
    }

    let out_dir = cache_dir().ok_or_else(|| "Could not locate a local cache folder.".to_string())?;
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| format!("Could not create cache folder: {e}"))?;
    let args = build_yt_dlp_args(&query, &out_dir)
        .ok_or_else(|| "Unsupported source query.".to_string())?;

    let mut cmd = Command::new("yt-dlp");
    cmd.args(&args);
    hide_console_window(&mut cmd);

    let output = cmd.output().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            "yt-dlp is not installed. Run `winget install yt-dlp.yt-dlp` and try again.".into()
        } else {
            format!("Could not run yt-dlp: {err}")
        }
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let tracks = parse_yt_dlp_output(&stdout);
    if !tracks.is_empty() {
        for track in &tracks {
            save_sidecar(track);
        }
        return Ok(tracks);
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("No playable audio returned by yt-dlp.")
        .trim();
    if !output.status.success() {
        return Err(detail.to_string());
    }
    Err("Downloaded file is not in a Sonos-compatible audio format (install ffmpeg to convert).".into())
}

#[cfg(windows)]
fn hide_console_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console_window(_cmd: &mut Command) {}

/// Parses lines emitted by `PRINT_TEMPLATE` into `Track` values.
pub fn parse_yt_dlp_output(stdout: &str) -> Vec<Track> {
    let mut tracks = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        let Some(rest) = line.strip_prefix(PRINT_PREFIX).and_then(|s| s.strip_prefix('\t'))
        else {
            continue;
        };
        let mut fields = rest.splitn(5, '\t');
        let title_raw = fields.next().unwrap_or("").trim();
        let artist_raw = fields.next().unwrap_or("").trim();
        let album_raw = fields.next().unwrap_or("").trim();
        let duration_raw = fields.next().unwrap_or("").trim();
        let filepath_raw = fields.next().unwrap_or("").trim();

        if filepath_raw.is_empty() {
            continue;
        }
        let path = PathBuf::from(filepath_raw);
        if !library::is_audio(&path) {
            continue;
        }

        // Start from disk metadata if present, then fill missing fields from yt-dlp output.
        let mut track = if path.is_file() {
            library::track_from_path(&path)
        } else {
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
            Track {
                id: hash_str(&path.to_string_lossy()),
                path: path.clone(),
                title: stem,
                artist: String::new(),
                album: String::new(),
                secs: 0,
                ext,
            }
        };

        let clean = |v: &str| {
            if v.is_empty() || v == "NA" || v == "None" {
                None
            } else {
                Some(v.to_string())
            }
        };

        if let Some(title) = clean(title_raw) {
            track.title = title;
        }
        if let Some(artist) = clean(artist_raw) {
            track.artist = artist;
        }
        track.album = clean(album_raw).unwrap_or_else(|| "YouTube".into());
        if track.secs == 0 {
            track.secs = parse_secs(duration_raw);
        }
        tracks.push(track);
    }
    tracks
}

fn sidecar_path(audio: &Path) -> PathBuf {
    let mut name = audio.as_os_str().to_os_string();
    name.push(".rustonos-meta");
    PathBuf::from(name)
}

/// Saves fetched track metadata alongside the cached file so titles survive restarts
/// even without `ffmpeg` tag embedding.
fn save_sidecar(track: &Track) {
    let content = format!(
        "{}\n{}\n{}\n{}\n",
        clean_line(&track.title),
        clean_line(&track.artist),
        clean_line(&track.album),
        track.secs
    );
    let _ = std::fs::write(sidecar_path(&track.path), content);
}

/// Fills track metadata from a `.rustonos-meta` sidecar if one exists.
pub fn apply_sidecar(track: &mut Track) {
    let Ok(raw) = std::fs::read_to_string(sidecar_path(&track.path)) else {
        return;
    };
    let mut lines = raw.lines();
    if let Some(title) = lines.next().map(str::trim).filter(|s| !s.is_empty()) {
        track.title = title.to_string();
    }
    if let Some(artist) = lines.next().map(str::trim).filter(|s| !s.is_empty()) {
        track.artist = artist.to_string();
    }
    if let Some(album) = lines.next().map(str::trim).filter(|s| !s.is_empty()) {
        track.album = album.to_string();
    }
    if let Some(secs) = lines.next().and_then(|s| s.trim().parse::<u32>().ok()) {
        if secs > 0 {
            track.secs = secs;
        }
    }
}

fn clean_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

fn parse_secs(raw: &str) -> u32 {
    if raw.is_empty() || raw == "NA" || raw == "None" {
        return 0;
    }
    raw.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v.round() as u32)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_youtube_spotify_and_search() {
        assert_eq!(classify("   "), SourceQuery::Empty);
        assert_eq!(
            classify("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            SourceQuery::YouTube {
                target: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
                playlist: false,
            }
        );
        assert_eq!(
            classify("youtu.be/dQw4w9WgXcQ?list=PL123"),
            SourceQuery::YouTube {
                target: "https://youtu.be/dQw4w9WgXcQ?list=PL123".into(),
                playlist: true,
            }
        );
        assert_eq!(
            classify("https://music.youtube.com/playlist?list=RDCLAK"),
            SourceQuery::YouTube {
                target: "https://music.youtube.com/playlist?list=RDCLAK".into(),
                playlist: true,
            }
        );
        assert_eq!(
            classify("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC"),
            SourceQuery::Spotify
        );
        assert_eq!(
            classify("spotify:track:4uLU6hMCjMI75M1A2tKUQC"),
            SourceQuery::Spotify
        );
        assert_eq!(
            classify("M83 Midnight City"),
            SourceQuery::Search {
                target: "ytsearch1:M83 Midnight City".into(),
            }
        );
    }

    #[test]
    fn parses_yt_dlp_lines_and_skips_non_audio() {
        let out = concat!(
            "noise line\n",
            "__RUSTONOS__\tMidnight City\tM83\tNA\t243.4\tC:\\Cache\\abc123.m4a\r\n",
            "__RUSTONOS__\tVideo Only\tChannel\tAlbum\t120\tC:\\Cache\\xyz.webm\n",
            "__RUSTONOS__\tTeardrop\tMassive Attack\tMezzanine\t330\t/tmp/def.mp3\n",
        );
        let tracks = parse_yt_dlp_output(out);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].title, "Midnight City");
        assert_eq!(tracks[0].artist, "M83");
        assert_eq!(tracks[0].album, "YouTube");
        assert_eq!(tracks[0].secs, 243);
        assert_eq!(tracks[0].ext, "m4a");
        assert_eq!(tracks[1].title, "Teardrop");
        assert_eq!(tracks[1].album, "Mezzanine");
        assert_eq!(tracks[1].secs, 330);
    }

    #[test]
    fn yt_dlp_args_separate_target_and_cap_playlists() {
        let single = SourceQuery::Search {
            target: "ytsearch1:--weird".into(),
        };
        let args = build_yt_dlp_args(&single, Path::new("C:\\cache")).unwrap();
        assert!(args.contains(&"--no-simulate".to_string()));
        assert!(args.contains(&"--no-playlist".to_string()));
        let sep = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[sep + 1], "ytsearch1:--weird");

        let playlist = SourceQuery::YouTube {
            target: "https://www.youtube.com/playlist?list=PL123".into(),
            playlist: true,
        };
        let pl_args = build_yt_dlp_args(&playlist, Path::new("C:\\cache")).unwrap();
        assert!(pl_args.contains(&"--yes-playlist".to_string()));
        assert!(pl_args.contains(&MAX_PLAYLIST_ITEMS.to_string()));
    }
}
