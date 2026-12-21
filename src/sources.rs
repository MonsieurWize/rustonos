//! Online music sources: resolves YouTube links and searches through `yt-dlp`
//! (automatically downloaded into the app's own folder on first use — no manual
//! install required), caching audio locally so the embedded media server can
//! stream it to Sonos with full byte-range seeking.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::library;
use crate::model::{Track, hash_str};

const MAX_PLAYLIST_ITEMS: &str = "25";
const MIN_BINARY_BYTES: u64 = 1_000_000;
const PRINT_PREFIX: &str = "__RUSTONOS__";
const PRINT_TEMPLATE: &str =
    "after_move:__RUSTONOS__\t%(title)s\t%(artist,uploader)s\t%(album)s\t%(duration)s\t%(filepath)s";

/// Where tracks fetched from online sources are stored between launches.
pub fn cache_dir() -> Option<PathBuf> {
    let base = dirs::data_local_dir().or_else(dirs::cache_dir)?;
    Some(base.join("Rustonos").join("sources"))
}

/// Where Rustonos stores its self-managed `yt-dlp` binary.
pub fn bin_dir() -> Option<PathBuf> {
    let base = dirs::data_local_dir().or_else(dirs::cache_dir)?;
    Some(base.join("Rustonos").join("bin"))
}

fn yt_dlp_binary_name() -> &'static str {
    if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    }
}

fn yt_dlp_download_url() -> &'static str {
    if cfg!(windows) {
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe"
    } else if cfg!(target_os = "macos") {
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_macos"
    } else {
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp"
    }
}

/// Finds a bundled, app-managed, or PATH `yt-dlp`, downloading it automatically
/// into [`bin_dir`] when missing so the user has nothing to install.
pub fn ensure_yt_dlp(on_status: impl Fn(&str)) -> Result<PathBuf, String> {
    if let Some(local) = existing_yt_dlp() {
        return Ok(local);
    }
    on_status("Downloading YouTube engine (first time only)…");
    download_yt_dlp()
}

fn existing_yt_dlp() -> Option<PathBuf> {
    let name = yt_dlp_binary_name();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    if let Some(dir) = bin_dir() {
        let managed = dir.join(name);
        if managed.is_file() {
            return Some(managed);
        }
    }
    find_in_path(name)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn download_yt_dlp() -> Result<PathBuf, String> {
    let dir = bin_dir().ok_or_else(|| "Could not locate an app data folder.".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not create bin folder: {e}"))?;

    let final_path = dir.join(yt_dlp_binary_name());
    let part_path = dir.join(format!("{}.part", yt_dlp_binary_name()));
    let _ = std::fs::remove_file(&part_path);

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .redirects(5)
        .build();
    let response = agent
        .get(yt_dlp_download_url())
        .set("User-Agent", "Rustonos/0.1")
        .call()
        .map_err(|e| format!("Could not download YouTube engine: {e}"))?;

    let mut reader = response.into_reader();
    let mut file = std::fs::File::create(&part_path)
        .map_err(|e| format!("Could not save YouTube engine: {e}"))?;

    let mut buf = [0u8; 64 * 1024];
    let mut header = Vec::with_capacity(4);
    let mut total = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Download interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        if header.len() < 4 {
            let take = (4 - header.len()).min(n);
            header.extend_from_slice(&buf[..take]);
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("Could not write YouTube engine: {e}"))?;
        total += n as u64;
    }
    let _ = file.flush();
    drop(file);

    if total < MIN_BINARY_BYTES || !has_valid_binary_header(&header) {
        let _ = std::fs::remove_file(&part_path);
        return Err("Downloaded YouTube engine file was invalid. Try again.".into());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&part_path, std::fs::Permissions::from_mode(0o755));
    }

    if let Err(err) = std::fs::rename(&part_path, &final_path) {
        let _ = std::fs::remove_file(&part_path);
        return Err(format!("Could not finalize YouTube engine: {err}"));
    }
    Ok(final_path)
}

fn has_valid_binary_header(header: &[u8]) -> bool {
    if cfg!(windows) {
        header.len() >= 2 && header[0] == b'M' && header[1] == b'Z'
    } else if cfg!(target_os = "macos") {
        // Mach-O 64-bit / universal fat binary magic bytes.
        matches!(
            header.get(..4),
            Some([0xcf, 0xfa, 0xed, 0xfe])
                | Some([0xfe, 0xed, 0xfa, 0xcf])
                | Some([0xca, 0xfe, 0xba, 0xbe])
                | Some([0xbe, 0xba, 0xfe, 0xca])
        )
    } else {
        // ELF binary or shell/python script (`#!`).
        header.starts_with(b"\x7fELF") || header.starts_with(b"#!")
    }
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

/// Fetches audio for `input` using the built-in `yt-dlp` binary (auto-downloaded
/// on first use) and returns the downloaded tracks. Blocking: call off the UI thread.
pub fn fetch(input: &str, on_status: impl Fn(&str)) -> Result<Vec<Track>, String> {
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

    let yt_dlp = ensure_yt_dlp(&on_status)?;
    on_status("Fetching audio from YouTube…");

    let out_dir = cache_dir().ok_or_else(|| "Could not locate a local cache folder.".to_string())?;
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| format!("Could not create cache folder: {e}"))?;
    let args = build_yt_dlp_args(&query, &out_dir)
        .ok_or_else(|| "Unsupported source query.".to_string())?;

    let mut cmd = Command::new(&yt_dlp);
    cmd.args(&args);
    hide_console_window(&mut cmd);

    let output = cmd
        .output()
        .map_err(|err| format!("Could not run YouTube engine: {err}"))?;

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

    #[test]
    fn validates_downloaded_binary_headers() {
        assert!(!has_valid_binary_header(b"<!DO"));
        assert!(!has_valid_binary_header(b""));
        if cfg!(windows) {
            assert!(has_valid_binary_header(b"MZ\x90\x00"));
        } else if cfg!(target_os = "macos") {
            assert!(has_valid_binary_header(&[0xcf, 0xfa, 0xed, 0xfe]));
        } else {
            assert!(has_valid_binary_header(b"\x7fELF"));
            assert!(has_valid_binary_header(b"#!/u"));
        }
    }
}
