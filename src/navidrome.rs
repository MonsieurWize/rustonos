//! Minimal Subsonic API client for Navidrome.
//!
//! The app reads the XML API (`f=xml`) so it does not need another JSON dependency. Network
//! calls are blocking and must be made from background tasks, never from the view.

use std::collections::HashSet;
use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::model::{Track, hash_str};

const API_VERSION: &str = "1.16.1";
const CLIENT: &str = "Rustonos";
const PAGE: usize = 500;
const MAX_TRACKS: usize = 20_000;
const MAX_COVER_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Normalized server URL without a trailing slash or `/rest` suffix.
    pub server: String,
    pub user: String,
    pub password: String,
}

impl Config {
    pub fn new(server: &str, user: &str, password: &str) -> Self {
        Self {
            server: normalize_server(server),
            user: user.trim().to_string(),
            password: password.to_string(),
        }
    }

    pub fn is_complete(&self) -> bool {
        !self.server.is_empty() && !self.user.is_empty() && !self.password.is_empty()
    }

    /// Builds `<server>/rest/<endpoint>.view?...` with authentication and response format.
    pub fn endpoint(&self, endpoint: &str, params: &[(&str, String)]) -> String {
        let mut url = format!("{}/rest/{endpoint}.view?", self.server);
        let mut first = true;
        let mut push = |key: &str, value: &str| {
            if !first {
                url.push('&');
            }
            first = false;
            url.push_str(key);
            url.push('=');
            url.push_str(&encode(value));
        };
        push("u", &self.user);
        // Subsonic token auth: md5(password + salt) plus the salt, so the password never
        // appears in a URL (which could be logged by a proxy or seen in a stream request).
        let salt = next_salt();
        push("t", &token(&self.password, &salt));
        push("s", &salt);
        push("v", API_VERSION);
        push("c", CLIENT);
        push("f", "xml");
        for (key, value) in params {
            push(key, value);
        }
        url
    }

    fn stream_url(&self, song_id: &str) -> String {
        self.endpoint(
            "stream",
            &[
                ("id", song_id.to_string()),
                ("format", "raw".into()),
                ("estimateContentLength", "true".into()),
            ],
        )
    }
}

fn normalize_server(server: &str) -> String {
    let mut s = server.trim().to_string();
    if s.is_empty() {
        return s;
    }
    if !s.contains("://") {
        s = format!("http://{s}");
    }
    while s.ends_with('/') {
        s.pop();
    }
    if let Some(rest) = s.strip_suffix("/rest") {
        s = rest.to_string();
    }
    s
}

/// RFC 3986 query component: keep unreserved characters (`-._~`) readable.
const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn encode(value: &str) -> String {
    utf8_percent_encode(value, QUERY).to_string()
}

fn next_salt() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}{:x}{:x}", nanos, count, std::process::id())
}

fn token(password: &str, salt: &str) -> String {
    format!("{:x}", md5::compute(format!("{password}{salt}")))
}

fn agent() -> ureq_tls::Agent {
    static AGENT: OnceLock<ureq_tls::Agent> = OnceLock::new();
    AGENT
        .get_or_init(|| crate::http::agent(Some(Duration::from_secs(20)), None))
        .clone()
}

/// Removes query strings from transport errors so credentials never reach logs or toasts.
fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_query = false;
    for ch in text.chars() {
        if ch == '?' {
            in_query = true;
            out.push('?');
            out.push('…');
        } else if in_query && (ch.is_whitespace() || ch == '\'' || ch == '"') {
            in_query = false;
            out.push(ch);
        } else if !in_query {
            out.push(ch);
        }
    }
    out
}

fn get_response(
    url: &str,
    label: &str,
) -> Result<ureq_tls::http::Response<ureq_tls::Body>, String> {
    let mut response = agent()
        .get(url)
        .call()
        .map_err(|err| format!("Navidrome {label}: {}", redact(&err.to_string())))?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let body = response.body_mut().read_to_string().unwrap_or_default();
        return Err(format!("Navidrome {label}: {}", api_error(&body, status)));
    }
    Ok(response)
}

fn call(config: &Config, endpoint: &str, params: &[(&str, String)]) -> Result<String, String> {
    let url = config.endpoint(endpoint, params);
    let mut response = get_response(&url, endpoint)?;
    response
        .body_mut()
        .read_to_string()
        .map_err(|err| format!("Navidrome {endpoint}: {err}"))
}

fn api_error(body: &str, status: u16) -> String {
    if let Ok(doc) = roxmltree::Document::parse(body) {
        if let Some(err) = doc.descendants().find(|n| n.has_tag_name("error")) {
            let message = err.attribute("message").unwrap_or("request failed");
            return match err.attribute("code") {
                Some(code) if !code.trim().is_empty() => format!("error {code}: {message}"),
                _ => message.to_string(),
            };
        }
    }
    format!("HTTP {status}")
}

fn document(xml: &str) -> Result<roxmltree::Document<'_>, String> {
    roxmltree::Document::parse(xml).map_err(|err| format!("Navidrome: invalid XML: {err}"))
}

/// Returns the Subsonic error message when the response has `status="failed"`.
fn ensure_ok(doc: &roxmltree::Document<'_>) -> Result<(), String> {
    let root = doc.root_element();
    if !root
        .attribute("status")
        .is_some_and(|status| status.eq_ignore_ascii_case("failed"))
    {
        return Ok(());
    }
    if let Some(err) = doc.descendants().find(|n| n.has_tag_name("error")) {
        let message = err.attribute("message").unwrap_or("request failed");
        return Err(match err.attribute("code") {
            Some(code) if !code.trim().is_empty() => {
                format!("Navidrome error {code}: {message}")
            }
            _ => format!("Navidrome: {message}"),
        });
    }
    Err("Navidrome request failed".into())
}

#[derive(Clone, Debug)]
struct Song {
    id: String,
    title: String,
    artist: String,
    album: String,
    secs: u32,
    ext: String,
    cover_id: Option<String>,
    added_at: u64,
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_offset(value: &str) -> Option<i64> {
    let (hours, minutes) = value.split_once(':')?;
    let hours: i64 = hours.parse().ok()?;
    let minutes: i64 = minutes.parse().ok()?;
    if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
        return None;
    }
    Some(hours * 3600 + minutes * 60)
}

/// Parses the Subsonic ISO-8601 `created` timestamp into Unix seconds.
fn parse_timestamp(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let (date, rest) = raw
        .split_once('T')
        .or_else(|| raw.split_once(' '))
        .unwrap_or((raw, ""));
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut time = rest;
    let mut offset = 0i64;
    if let Some(idx) = time.find(['Z', 'z']) {
        time = &time[..idx];
    } else if let Some(idx) = time.find('+') {
        offset = parse_offset(time[idx + 1..].trim())?;
        time = &time[..idx];
    } else if let Some(idx) = time[1..].find('-').map(|idx| idx + 1) {
        offset = -parse_offset(time[idx + 1..].trim())?;
        time = &time[..idx];
    }
    let clock = time.split('.').next().unwrap_or(time);
    let mut clock_parts = clock.split(':');
    let hours: i64 = clock_parts.next().unwrap_or("0").parse().ok()?;
    let minutes: i64 = clock_parts.next().unwrap_or("0").parse().ok()?;
    let seconds: i64 = clock_parts.next().unwrap_or("0").parse().ok()?;
    if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) || !(0..=60).contains(&seconds) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let total = days
        .checked_mul(86_400)?
        .checked_add(hours * 3600 + minutes * 60 + seconds)?
        .checked_sub(offset)?;
    u64::try_from(total).ok()
}

fn attr_or(node: roxmltree::Node<'_, '_>, name: &str, fallback: &str) -> String {
    node.attribute(name)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn ext_from_mime(mime: &str) -> Option<&'static str> {
    // `contentType` can include parameters such as `audio/mpeg; charset=...`.
    let mime = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match mime.as_str() {
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/flac" | "audio/x-flac" => Some("flac"),
        "audio/mp4" | "audio/x-m4a" | "audio/aac" => Some("m4a"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "audio/aiff" | "audio/x-aiff" => Some("aiff"),
        "audio/ogg" => Some("ogg"),
        "audio/opus" => Some("opus"),
        "audio/webm" => Some("opus"),
        "audio/x-ms-wma" | "audio/wma" => Some("wma"),
        _ => None,
    }
}

fn song_from_node(node: roxmltree::Node<'_, '_>, cover_fallback: Option<&str>) -> Option<Song> {
    let id = node.attribute("id")?.trim();
    if id.is_empty() {
        return None;
    }
    let title = attr_or(node, "title", "Untitled");
    let artist = attr_or(node, "artist", "");
    let album = attr_or(node, "album", "");
    let secs = node
        .attribute("duration")
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let ext = node
        .attribute("suffix")
        .map(|value| value.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .or_else(|| node.attribute("contentType").and_then(ext_from_mime).map(str::to_string))
        .or_else(|| {
            node.attribute("path")
                .and_then(|path| path.rsplit_once('.'))
                .map(|(_, ext)| ext.trim().to_ascii_lowercase())
                .filter(|ext| !ext.is_empty() && ext.len() <= 5)
        })
        .unwrap_or_else(|| "mp3".into());
    let cover_id = node
        .attribute("coverArt")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(cover_fallback)
        .map(str::to_string);
    let added_at = node
        .attribute("created")
        .and_then(parse_timestamp)
        .unwrap_or(0);
    Some(Song {
        id: id.to_string(),
        title,
        artist,
        album,
        secs,
        ext,
        cover_id,
        added_at,
    })
}

fn parse_songs(
    doc: &roxmltree::Document<'_>,
    cover_fallback: Option<&str>,
) -> Vec<Song> {
    doc.descendants()
        .filter(|node| node.has_tag_name("song"))
        .filter_map(|node| song_from_node(node, cover_fallback))
        .collect()
}

fn to_track(config: &Config, song: Song) -> Track {
    let id = hash_str(&format!("navidrome:{}:{}", config.server, song.id));
    Track {
        id,
        path: PathBuf::from(format!("navidrome:{}", song.id)),
        title: song.title,
        artist: song.artist,
        album: song.album,
        secs: song.secs,
        ext: song.ext,
        cover_id: song.cover_id,
        remote_url: Some(config.stream_url(&song.id)),
        added_at: song.added_at,
    }
}

fn dedup_tracks(config: &Config, songs: Vec<Song>) -> Vec<Track> {
    let mut seen = HashSet::new();
    let mut tracks = Vec::with_capacity(songs.len());
    for song in songs {
        let track = to_track(config, song);
        if seen.insert(track.id) {
            tracks.push(track);
        }
    }
    tracks
}

/// Checks that the server is reachable and accepts the credentials.
pub fn ping(config: &Config) -> Result<(), String> {
    let body = call(config, "ping", &[])?;
    let doc = document(&body)?;
    ensure_ok(&doc)
}

/// Reads the whole Navidrome music library as Rustonos tracks.
pub fn fetch_all(config: &Config) -> Result<Vec<Track>, String> {
    ping(config)?;
    let mut songs = fetch_search_all(config)?;
    if songs.is_empty() {
        // Some Subsonic-compatible servers treat an empty search query as no match. Fall back
        // to listing albums and reading each album's songs.
        songs = fetch_album_songs(config)?;
    }
    Ok(dedup_tracks(config, songs))
}

fn fetch_search_all(config: &Config) -> Result<Vec<Song>, String> {
    let mut all = Vec::new();
    let mut seen = HashSet::new();
    let mut offset = 0usize;
    loop {
        let params = [
            ("query", String::new()),
            ("songCount", PAGE.to_string()),
            ("songOffset", offset.to_string()),
            ("albumCount", "0".into()),
            ("artistCount", "0".into()),
        ];
        let body = call(config, "search3", &params)?;
        let doc = document(&body)?;
        ensure_ok(&doc)?;
        let page = parse_songs(&doc, None);
        let page_len = page.len();
        let mut fresh = 0usize;
        for song in page {
            if seen.insert(song.id.clone()) {
                all.push(song);
                fresh += 1;
            }
        }
        if page_len == 0
            || fresh == 0
            || all.len() >= MAX_TRACKS
            || offset.saturating_add(page_len) >= MAX_TRACKS
        {
            break;
        }
        offset += page_len;
    }
    Ok(all)
}

fn fetch_album_songs(config: &Config) -> Result<Vec<Song>, String> {
    let mut albums: Vec<(String, Option<String>)> = Vec::new();
    let mut seen_albums = HashSet::new();
    let mut offset = 0usize;
    const MAX_ALBUMS: usize = 4_000;
    loop {
        let params = [
            ("type", "alphabeticalByName".to_string()),
            ("size", PAGE.to_string()),
            ("offset", offset.to_string()),
        ];
        let body = call(config, "getAlbumList2", &params)?;
        let doc = document(&body)?;
        ensure_ok(&doc)?;
        let page: Vec<(String, Option<String>)> = doc
            .descendants()
            .filter(|node| node.has_tag_name("album"))
            .filter_map(|node| {
                let id = node.attribute("id")?.trim();
                if id.is_empty() {
                    return None;
                }
                let cover = node
                    .attribute("coverArt")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                Some((id.to_string(), cover))
            })
            .collect();
        let page_len = page.len();
        let mut fresh = 0usize;
        for album in page {
            if seen_albums.insert(album.0.clone()) {
                albums.push(album);
                fresh += 1;
            }
        }
        if page_len == 0
            || fresh == 0
            || albums.len() >= MAX_ALBUMS
            || offset.saturating_add(page_len) >= MAX_ALBUMS
        {
            break;
        }
        offset += page_len;
    }

    let mut songs = Vec::new();
    for (album_id, cover) in albums {
        let body = call(config, "getAlbum", &[("id", album_id)])?;
        let doc = document(&body)?;
        ensure_ok(&doc)?;
        songs.extend(parse_songs(&doc, cover.as_deref()));
        if songs.len() >= MAX_TRACKS {
            songs.truncate(MAX_TRACKS);
            break;
        }
    }
    Ok(songs)
}

/// Picks `count` random songs from the whole Navidrome library.
pub fn fetch_random(config: &Config, count: usize) -> Result<Vec<Track>, String> {
    let size = count.clamp(1, 500);
    let body = call(config, "getRandomSongs", &[("size", size.to_string())])?;
    let doc = document(&body)?;
    ensure_ok(&doc)?;
    Ok(dedup_tracks(config, parse_songs(&doc, None)))
}

/// Downloads one cover-art image. The caller decodes the bytes through Rune's image cache.
pub fn fetch_cover(config: &Config, cover_id: &str, size: u32) -> Result<Vec<u8>, String> {
    let cover_id = cover_id.trim();
    if cover_id.is_empty() {
        return Err("Navidrome cover: missing cover id".into());
    }
    let url = config.endpoint(
        "getCoverArt",
        &[
            ("id", cover_id.to_string()),
            ("size", size.to_string()),
        ],
    );
    let response = get_response(&url, "getCoverArt")?;
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_COVER_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Navidrome getCoverArt: {err}"))?;
    if bytes.is_empty() {
        return Err("Navidrome getCoverArt: empty response".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
    <subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1">
      <searchResult3>
        <song id="song-1" title="Blue &amp; Green" album="LP" artist="A &lt;B&gt;" duration="181"
              suffix="flac" coverArt="cover-9" contentType="audio/flac" path="A/LP/01.flac"
              created="2024-01-15T10:30:00.000Z"/>
        <song id="song-2" title="No Suffix" duration="42" contentType="audio/mpeg" path="x/y.mp3"/>
        <song id="song-3" title="Odd Ext" duration="10" suffix=".ogg"/>
      </searchResult3>
    </subsonic-response>"#;

    #[test]
    fn endpoint_normalizes_and_encodes_credentials() {
        let config = Config::new("192.168.1.10:4533/rest/", " me ", "p&ss word?");
        assert_eq!(config.server, "http://192.168.1.10:4533");
        let url = config.endpoint("ping", &[]);
        assert!(url.starts_with("http://192.168.1.10:4533/rest/ping.view?"));
        assert!(url.contains("u=me"));
        assert!(url.contains("&t="));
        assert!(url.contains("&s="));
        assert!(!url.contains("p="), "{url}");
        assert!(!url.contains("p%26ss"), "{url}");
        assert!(url.contains("v=1.16.1"));
        assert!(url.contains("c=Rustonos"));
        assert!(url.contains("f=xml"));
        assert_eq!(token("secret", "abc"), "c42b93a1ac3b382e88071510296a96ce");
    }

    #[test]
    fn endpoint_builds_stream_and_cover_urls() {
        let config = Config::new("https://music.example.test", "alice", "secret");
        let stream = config.stream_url("song-1");
        assert!(stream.starts_with("https://music.example.test/rest/stream.view?"));
        assert!(stream.contains("id=song-1"));
        assert!(stream.contains("format=raw"));
        assert!(stream.contains("estimateContentLength=true"));
        let cover = config.endpoint(
            "getCoverArt",
            &[("id", "cover-9".into()), ("size", "400".into())],
        );
        assert!(cover.contains("id=cover-9"));
        assert!(cover.contains("size=400"));
    }

    #[test]
    fn search_xml_parses_tracks_with_metadata_and_cover() {
        let config = Config::new("http://localhost:4533", "alice", "secret");
        let doc = document(SEARCH_XML).unwrap();
        ensure_ok(&doc).unwrap();
        let songs = parse_songs(&doc, None);
        assert_eq!(songs.len(), 3);
        let tracks = dedup_tracks(&config, songs);
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].title, "Blue & Green");
        assert_eq!(tracks[0].artist, "A <B>");
        assert_eq!(tracks[0].album, "LP");
        assert_eq!(tracks[0].secs, 181);
        assert_eq!(tracks[0].ext, "flac");
        assert_eq!(tracks[0].cover_id.as_deref(), Some("cover-9"));
        assert_eq!(tracks[0].added_at, 1_705_314_600);
        assert!(tracks[0]
            .remote_url
            .as_deref()
            .unwrap()
            .contains("/rest/stream.view?"));
        assert_eq!(tracks[1].ext, "mp3");
        assert!(tracks[1].cover_id.is_none());
        assert_eq!(tracks[2].ext, "ogg");
    }

    #[test]
    fn created_timestamps_parse_iso8601_with_offsets_and_fraction() {
        assert_eq!(parse_timestamp("2024-01-15T10:30:00Z"), Some(1_705_314_600));
        assert_eq!(
            parse_timestamp("2024-01-15T10:30:00.000Z"),
            Some(1_705_314_600)
        );
        assert_eq!(
            parse_timestamp("2024-01-15T11:30:00+01:00"),
            Some(1_705_314_600)
        );
        assert_eq!(
            parse_timestamp("2024-01-15T05:30:00-05:00"),
            Some(1_705_314_600)
        );
        assert_eq!(parse_timestamp("2024-01-15T10:30:00"), Some(1_705_314_600));
        assert_eq!(parse_timestamp(""), None);
        assert_eq!(parse_timestamp("not-a-date"), None);
    }

    #[test]
    fn fetch_all_reads_xml_pages_from_server() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().map(|addr| addr.port()).unwrap();
        let worker = std::thread::spawn(move || {
            for request in server.incoming_requests().take(3) {
                let url = request.url().to_string();
                let body = if url.starts_with("/rest/ping.view?") {
                    r#"<subsonic-response status="ok" version="1.16.1"/>"#.to_string()
                } else {
                    assert!(url.starts_with("/rest/search3.view?"), "{url}");
                    if url.contains("songOffset=0") {
                        SEARCH_XML.to_string()
                    } else {
                        assert!(url.contains("songOffset=3"), "{url}");
                        r#"<subsonic-response status="ok" version="1.16.1"><searchResult3/></subsonic-response>"#.to_string()
                    }
                };
                request
                    .respond(tiny_http::Response::from_string(body))
                    .unwrap();
            }
        });
        let config = Config::new(&format!("127.0.0.1:{port}"), "alice", "secret");
        let tracks = fetch_all(&config).unwrap();
        worker.join().unwrap();
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].artist, "A <B>");
        assert_eq!(tracks[0].cover_id.as_deref(), Some("cover-9"));
    }

    #[test]
    fn failed_response_reports_server_message() {
        let xml = r#"<subsonic-response status="failed">
            <error code="40" message="Wrong username or password"/>
        </subsonic-response>"#;
        let doc = document(xml).unwrap();
        let err = ensure_ok(&doc).unwrap_err();
        assert!(err.contains("40"), "{err}");
        assert!(err.contains("Wrong username or password"), "{err}");
    }

    #[test]
    fn transport_errors_redact_query_credentials() {
        let text = "http://host/rest/ping.view?u=a&p=secret: Connection Failed";
        let clean = redact(text);
        assert!(!clean.contains("secret"), "{clean}");
        assert!(clean.contains("Connection Failed"), "{clean}");
    }
}
