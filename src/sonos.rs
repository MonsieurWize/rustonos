//! Sonos over UPnP: SSDP discovery, device description parsing and AVTransport /
//! RenderingControl SOAP calls.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::library::content_type;
use crate::logging;
use crate::model::{Playback, Speaker, Track, TransportKind};

const AV: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const RC: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const ZONE_PLAYER: &str = "urn:schemas-upnp-org:device:ZonePlayer:1";

fn agent() -> ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(4))
                .build()
        })
        .clone()
}

/// Sonos may not answer `Play` for a live stream until it has opened and buffered it.
fn slow_agent() -> ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(20))
                .build()
        })
        .clone()
}

/// Finds Sonos players on the local network with SSDP, then reads their descriptions.
/// `interface` is the IPv4 address of the network card to send the multicast on; `None` uses
/// the OS default route. Blocking: call it off the UI thread. Returns an empty list when nothing
/// answers.
pub fn discover(interface: Option<Ipv4Addr>) -> Vec<Speaker> {
    let sock = match discovery_socket(interface) {
        Ok(sock) => sock,
        Err(err) => {
            logging::push(format!("SSDP socket failed: {err}"));
            return Vec::new();
        }
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(450)));
    let message = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {ZONE_PLAYER}\r\n\r\n"
    );
    let multicast: SocketAddr = "239.255.255.250:1900".parse().unwrap();
    for _ in 0..3 {
        let _ = sock.send_to(message.as_bytes(), multicast);
    }

    let started = Instant::now();
    let mut locations: Vec<String> = Vec::new();
    let mut buf = [0u8; 4096];
    while started.elapsed() < Duration::from_millis(2400) {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                if let Some(loc) = header(&text, "location") {
                    if !locations.iter().any(|l| l == &loc) {
                        locations.push(loc);
                    }
                }
            }
            Err(_) => { /* timeout: keep listening until the window closes */ }
        }
    }

    let agent = agent();
    let mut speakers: Vec<Speaker> = Vec::new();
    for location in locations {
        if let Ok(xml) = http_get(&agent, &location) {
            if let Some(sp) = parse_description(&location, &xml) {
                if !speakers.iter().any(|s| s.id == sp.id) {
                    speakers.push(sp);
                }
            }
        }
    }
    speakers.sort_by(|a, b| a.room.to_lowercase().cmp(&b.room.to_lowercase()));
    speakers
}

/// Builds the UDP socket used for SSDP. Binding the multicast interface is what makes
/// multi-homed Windows PCs send M-SEARCH out of the selected Ethernet/Wi-Fi card instead of a
/// Hyper-V or VPN adapter.
fn discovery_socket(interface: Option<Ipv4Addr>) -> std::io::Result<UdpSocket> {
    let Some(ip) = interface else {
        return UdpSocket::bind("0.0.0.0:0");
    };
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())?;
    socket.set_multicast_if_v4(&ip)?;
    Ok(socket.into())
}

fn header(message: &str, name: &str) -> Option<String> {
    for line in message.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case(name) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn http_get(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    agent
        .get(url)
        .call()
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|e| e.to_string())
}

/// Parses a Sonos device description (`/xml/device_description.xml`).
pub fn parse_description(location: &str, xml: &str) -> Option<Speaker> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let device = doc
        .descendants()
        .find(|n| n.has_tag_name("device") && !n.is_root())?;
    let child = |name: &str| {
        device
            .children()
            .find(|n| n.has_tag_name(name))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    };
    let room = child("roomName").or_else(|| child("friendlyName"))?;
    let model = child("modelName").unwrap_or_else(|| "Sonos".into());
    let id = child("UDN")?;

    let base = base_url(location)?;
    let mut av = None;
    let mut rc = None;
    for service in doc.descendants().filter(|n| n.has_tag_name("service")) {
        let text = |name: &str| {
            service
                .children()
                .find(|n| n.has_tag_name(name))
                .and_then(|n| n.text())
                .map(str::trim)
                .unwrap_or("")
        };
        let kind = text("serviceType");
        let control = resolve_url(&base, text("controlURL"));
        // Match the exact service name: GroupRenderingControl also contains
        // "RenderingControl" and rejects per-player volume actions with HTTP 500.
        if kind.starts_with("urn:schemas-upnp-org:service:AVTransport:") {
            av = control;
        } else if kind.starts_with("urn:schemas-upnp-org:service:RenderingControl:") {
            rc = control;
        }
    }
    Some(Speaker {
        id,
        room,
        model,
        av_control: av?,
        rc_control: rc?,
    })
}

fn base_url(location: &str) -> Option<String> {
    let (scheme, rest) = location.split_once("://")?;
    let host = rest.split('/').next()?;
    if host.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{host}"))
}

fn resolve_url(base: &str, control: &str) -> Option<String> {
    let control = control.trim();
    if control.is_empty() {
        return None;
    }
    if control.starts_with("http://") || control.starts_with("https://") {
        Some(control.to_string())
    } else if control.starts_with('/') {
        Some(format!("{base}{control}"))
    } else {
        Some(format!("{base}/{control}"))
    }
}

fn soap(
    speaker: &Speaker,
    control: &str,
    service: &str,
    action: &str,
    args: &str,
) -> Result<String, String> {
    soap_with(&agent(), speaker, control, service, action, args)
}

fn soap_with(
    agent: &ureq::Agent,
    _speaker: &Speaker,
    control: &str,
    service: &str,
    action: &str,
    args: &str,
) -> Result<String, String> {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{service}\">{args}</u:{action}></s:Body></s:Envelope>"
    );
    let soap_action = format!("\"{service}#{action}\"");
    let response = agent
        .post(control)
        .set("Content-Type", "text/xml; charset=\"utf-8\"")
        .set("SOAPACTION", &soap_action)
        .send_string(&body);
    match response {
        Ok(res) => res.into_string().map_err(|e| format!("{action}: {e}")),
        Err(ureq::Error::Status(code, res)) => {
            let detail = res.into_string().unwrap_or_default();
            Err(format!(
                "{action} failed (HTTP {code}): {}",
                upnp_error(&detail)
            ))
        }
        Err(e) => Err(format!("{action}: {e}")),
    }
}

fn upnp_error(xml: &str) -> String {
    text_of(xml, "errorDescription").unwrap_or_else(|| "speaker refused the command".into())
}

fn text_of(xml: &str, name: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    doc.descendants()
        .find(|n| n.has_tag_name(name))
        .and_then(|n| n.text())
        .map(|t| t.trim().to_string())
}

fn av(speaker: &Speaker, action: &str, args: &str) -> Result<String, String> {
    soap(speaker, &speaker.av_control, AV, action, args)
}

fn av_with(agent: &ureq::Agent, speaker: &Speaker, action: &str, args: &str) -> Result<String, String> {
    soap_with(agent, speaker, &speaker.av_control, AV, action, args)
}

fn rc(speaker: &Speaker, action: &str, args: &str) -> Result<String, String> {
    soap(speaker, &speaker.rc_control, RC, action, args)
}

/// Reads transport state, position, current track metadata and volume.
pub fn status(speaker: &Speaker) -> Result<Playback, String> {
    let mut playback = transport_status(speaker)?;

    // Some players briefly refuse GetVolume with HTTP 500 while they are buffering a
    // stream; keep reporting transport state and let the UI keep its last volume.
    playback.volume = match rc(
        speaker,
        "GetVolume",
        "<InstanceID>0</InstanceID><Channel>Master</Channel>",
    ) {
        Ok(response) => text_of(&response, "CurrentVolume")
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(0.0)
            / 100.0,
        Err(_) => -1.0,
    };
    Ok(playback)
}

struct TransportStatus {
    playback: Playback,
    current_uri: String,
    queue_length: Option<u32>,
}

fn transport_status_details(speaker: &Speaker) -> Result<TransportStatus, String> {
    let info = av(speaker, "GetTransportInfo", "<InstanceID>0</InstanceID>")?;
    let state = text_of(&info, "CurrentTransportState").unwrap_or_default();

    let position = av(speaker, "GetPositionInfo", "<InstanceID>0</InstanceID>")?;
    let duration = parse_duration(&text_of(&position, "TrackDuration").unwrap_or_default());
    let elapsed = parse_duration(&text_of(&position, "RelTime").unwrap_or_default());
    let track_no = text_of(&position, "Track")
        .and_then(|t| t.parse::<u32>().ok())
        .unwrap_or(0);
    let metadata = text_of(&position, "TrackMetaData").unwrap_or_default();
    let track_uri = text_of(&position, "TrackURI").unwrap_or_default();
    let (title, artist, album) = parse_didl(&metadata);
    let rustonos_track_id = parse_rustonos_track_id(&track_uri, &metadata);

    // GetPositionInfo.TrackURI can describe the current media item even when the transport is
    // playing from the Sonos queue. GetMediaInfo.CurrentURI tells us which transport is active.
    let media = av(speaker, "GetMediaInfo", "<InstanceID>0</InstanceID>")?;
    let current_uri = text_of(&media, "CurrentURI").unwrap_or_default();
    let queue_length = text_of(&media, "NrTracks").and_then(|value| value.parse::<u32>().ok());

    let idle = track_uri.is_empty()
        && state == "STOPPED"
        && track_no == 0
        && title.is_empty()
        && artist.is_empty()
        && album.is_empty()
        && duration == 0;
    let transport = classify_transport(speaker, &track_uri, &current_uri, idle);

    Ok(TransportStatus {
        playback: Playback {
            state,
            title,
            artist,
            album,
            position: elapsed,
            duration,
            volume: 0.0,
            track_no,
            rustonos_track_id,
            transport,
        },
        current_uri,
        queue_length,
    })
}

fn transport_status(speaker: &Speaker) -> Result<Playback, String> {
    transport_status_details(speaker).map(|status| status.playback)
}

fn classify_transport(
    speaker: &Speaker,
    track_uri: &str,
    current_uri: &str,
    idle: bool,
) -> TransportKind {
    let track_kind = transport_kind(speaker, track_uri);
    let media_kind = transport_kind(speaker, current_uri);
    if track_kind == TransportKind::SonosQueue || media_kind == TransportKind::SonosQueue {
        TransportKind::SonosQueue
    } else if track_kind == TransportKind::Unknown {
        if idle {
            TransportKind::Direct
        } else {
            media_kind
        }
    } else {
        track_kind
    }
}

fn transport_kind(speaker: &Speaker, track_uri: &str) -> TransportKind {
    if track_uri.is_empty() {
        TransportKind::Unknown
    } else if track_uri == queue_uri(&speaker.id) {
        TransportKind::SonosQueue
    } else {
        TransportKind::Direct
    }
}

fn parse_media_url(url: &str) -> Option<u64> {
    let (url, query) = url.split_once('?').unwrap_or((url, ""));
    if !query.split('&').any(|part| part == "rustonos=1") {
        return None;
    }
    let path = url.split_once("://").map_or(url, |(_, rest)| {
        rest.split_once('/').map_or("", |(_, path)| path)
    });
    path.trim_start_matches('/')
        .strip_prefix("media/")?
        .split('.')
        .next()?
        .parse()
        .ok()
}

fn parse_rustonos_track_id(uri: &str, metadata: &str) -> Option<u64> {
    if let Ok(doc) = roxmltree::Document::parse(metadata) {
        if let Some(item) = doc.descendants().find(|node| node.has_tag_name("item")) {
            if let Some(id) = item
                .attribute("id")
                .and_then(|id| id.strip_prefix("rustonos-"))
                .and_then(|id| id.parse().ok())
            {
                return Some(id);
            }
            if let Some(id) = item
                .descendants()
                .find(|node| node.has_tag_name("res"))
                .and_then(|node| node.text())
                .and_then(parse_media_url)
            {
                return Some(id);
            }
        }
    }
    parse_media_url(uri)
}

/// Reads title / creator / album out of DIDL-Lite metadata.
pub fn parse_didl(xml: &str) -> (String, String, String) {
    if xml.trim().is_empty() {
        return (String::new(), String::new(), String::new());
    }
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return (String::new(), String::new(), String::new());
    };
    let find = |names: &[&str]| {
        doc.descendants()
            .find(|n| names.iter().any(|name| n.has_tag_name(*name)))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .unwrap_or_default()
    };
    (
        find(&["title"]),
        find(&["creator", "artist"]),
        find(&["album"]),
    )
}

/// Builds the queue URI expected by Sonos. Device descriptions use a `uuid:` UDN,
/// while `x-rincon-queue` expects the bare RINCON identifier.
fn queue_uri(speaker_id: &str) -> String {
    let id = speaker_id.strip_prefix("uuid:").unwrap_or(speaker_id);
    format!("x-rincon-queue:{id}#0")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueInsert {
    End,
    At(u32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueAdd {
    pub first_track: Option<u32>,
    pub new_queue_length: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueEditError {
    pub message: String,
    pub may_have_changed: bool,
}

impl QueueEditError {
    fn preflight(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            may_have_changed: false,
        }
    }

    fn mutation(message: impl Into<String>, may_have_changed: bool) -> Self {
        Self {
            message: message.into(),
            may_have_changed,
        }
    }
}

fn add_uri_to_queue(
    speaker: &Speaker,
    track: &Track,
    url: &str,
    insert: QueueInsert,
) -> Result<QueueAdd, String> {
    let metadata = didl(track, url);
    // Sonos inserts before DesiredFirstTrackNumberEnqueued in normal play mode.
    // EnqueueAsNext is only honored in shuffle mode, so insert by position instead.
    let (desired, next) = match insert {
        QueueInsert::End => (0, 0),
        QueueInsert::At(position) => (position, 0),
    };
    let args = format!(
        "<InstanceID>0</InstanceID><EnqueuedURI>{}</EnqueuedURI><EnqueuedURIMetaData>{}</EnqueuedURIMetaData><DesiredFirstTrackNumberEnqueued>{desired}</DesiredFirstTrackNumberEnqueued><EnqueueAsNext>{next}</EnqueueAsNext>",
        escape_xml(url),
        escape_xml(&metadata)
    );
    let response = av(speaker, "AddURIToQueue", &args)?;
    Ok(QueueAdd {
        first_track: text_of(&response, "FirstTrackNumberEnqueued")
            .and_then(|value| value.parse().ok()),
        new_queue_length: text_of(&response, "NewQueueLength")
            .and_then(|value| value.parse().ok()),
    })
}

fn set_queue_transport(speaker: &Speaker) -> Result<(), String> {
    let uri = queue_uri(&speaker.id);
    av(
        speaker,
        "SetAVTransportURI",
        &format!(
            "<InstanceID>0</InstanceID><CurrentURI>{}</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
            escape_xml(&uri)
        ),
    )?;
    Ok(())
}

/// Replaces the speaker queue with `tracks`, starts at `start` (zero-based) and plays.
/// Every Rustonos playback, including a single track, uses the real Sonos queue.
/// `urls[i]` must be the media-server URL for `tracks[i]`.
pub fn play_queue(
    speaker: &Speaker,
    tracks: &[Track],
    urls: &[String],
    start: usize,
) -> Result<(), String> {
    if tracks.is_empty() || tracks.len() != urls.len() {
        return Err("Empty queue".into());
    }
    let start = start.min(tracks.len() - 1);

    av(
        speaker,
        "RemoveAllTracksFromQueue",
        "<InstanceID>0</InstanceID>",
    )?;
    for (track, url) in tracks.iter().zip(urls) {
        add_uri_to_queue(speaker, track, url, QueueInsert::End)?;
    }
    set_queue_transport(speaker)?;
    seek_track(speaker, start + 1)?;
    play(speaker)?;
    Ok(())
}

fn verify_add(
    add: QueueAdd,
    expected_first: u32,
    expected_length: u32,
) -> Result<QueueAdd, QueueEditError> {
    if add.first_track != Some(expected_first)
        || add.new_queue_length != Some(expected_length)
    {
        return Err(QueueEditError::mutation(
            "The speaker did not confirm the queue position",
            true,
        ));
    }
    Ok(add)
}

pub fn add_to_queue(
    speaker: &Speaker,
    expected_track_id: u64,
    expected_track_no: u32,
    track: &Track,
    url: &str,
    insert: QueueInsert,
    expected_first: u32,
    expected_length: u32,
) -> Result<QueueAdd, QueueEditError> {
    let snapshot = transport_status_details(speaker).map_err(QueueEditError::preflight)?;
    let playback = &snapshot.playback;
    if playback.transport != TransportKind::SonosQueue
        || playback.rustonos_track_id != Some(expected_track_id)
        || expected_track_no == 0
        || playback.track_no != expected_track_no
    {
        return Err(QueueEditError::preflight(
            "The speaker queue changed before the command",
        ));
    }
    if transport_kind(speaker, &snapshot.current_uri) != TransportKind::SonosQueue
        || snapshot.queue_length != Some(expected_length.saturating_sub(1))
    {
        return Err(QueueEditError::preflight(
            "The speaker queue changed before the command",
        ));
    }
    let add = add_uri_to_queue(speaker, track, url, insert)
        .map_err(|err| QueueEditError::mutation(err, true))?;
    verify_add(add, expected_first, expected_length)
}

fn reorder_track_to_top(speaker: &Speaker, index: usize) -> Result<(), String> {
    av(
        speaker,
        "ReorderTracksInQueue",
        &format!(
            "<InstanceID>0</InstanceID><StartingIndex>{}</StartingIndex><NumberOfTracks>1</NumberOfTracks><InsertBefore>1</InsertBefore><UpdateID></UpdateID>",
            index + 1
        ),
    )?;
    Ok(())
}

/// Preflights a trusted queue mirror, moves the selected queue row to the top when needed, then
/// seeks to and plays it without clearing or rebuilding the Sonos queue.
pub fn play_queue_track(
    speaker: &Speaker,
    expected_track_id: u64,
    expected_track_no: u32,
    expected_length: u32,
    selected_index: usize,
    reorder_to_top: bool,
    closing: &AtomicBool,
) -> Result<(), QueueEditError> {
    if closing.load(Ordering::Acquire) {
        return Err(QueueEditError::preflight("application is shutting down"));
    }
    let snapshot = transport_status_details(speaker).map_err(QueueEditError::preflight)?;
    let playback = &snapshot.playback;
    if playback.transport != TransportKind::SonosQueue
        || playback.rustonos_track_id != Some(expected_track_id)
        || expected_track_no == 0
        || playback.track_no != expected_track_no
        || transport_kind(speaker, &snapshot.current_uri) != TransportKind::SonosQueue
        || snapshot.queue_length != Some(expected_length)
        || selected_index >= expected_length as usize
    {
        return Err(QueueEditError::preflight(
            "The speaker queue changed before the command",
        ));
    }
    if reorder_to_top {
        if selected_index == 0 {
            return Err(QueueEditError::preflight(
                "The speaker queue changed before the command",
            ));
        }
        if closing.load(Ordering::Acquire) {
            return Err(QueueEditError::preflight("application is shutting down"));
        }
        reorder_track_to_top(speaker, selected_index)
            .map_err(|err| QueueEditError::mutation(err, true))?;
    }
    if closing.load(Ordering::Acquire) {
        return Err(QueueEditError::mutation("application is shutting down", true));
    }
    let target_track_no = if reorder_to_top {
        1
    } else {
        selected_index + 1
    };
    seek_track(speaker, target_track_no).map_err(|err| QueueEditError::mutation(err, true))?;
    play(speaker).map_err(|err| QueueEditError::mutation(err, true))?;
    Ok(())
}

pub fn start_queue(
    speaker: &Speaker,
    track: &Track,
    url: &str,
    closing: &AtomicBool,
) -> Result<QueueAdd, QueueEditError> {
    if closing.load(Ordering::Acquire) {
        return Err(QueueEditError::preflight("application is shutting down"));
    }
    let before = transport_status(speaker).map_err(QueueEditError::preflight)?;
    if matches!(
        before.state.as_str(),
        "PLAYING" | "PAUSED_PLAYBACK" | "TRANSITIONING"
    ) {
        return Err(QueueEditError::preflight(
            "Playback started before the queue command",
        ));
    }
    av(
        speaker,
        "RemoveAllTracksFromQueue",
        "<InstanceID>0</InstanceID>",
    )
    .map_err(|err| QueueEditError::mutation(err, true))?;
    let add = add_uri_to_queue(speaker, track, url, QueueInsert::At(1))
        .map_err(|err| QueueEditError::mutation(err, true))?;
    verify_add(add, 1, 1)?;
    if closing.load(Ordering::Acquire) {
        return Err(QueueEditError::mutation("application is shutting down", true));
    }
    set_queue_transport(speaker).map_err(|err| QueueEditError::mutation(err, true))?;
    seek_track(speaker, 1).map_err(|err| QueueEditError::mutation(err, true))?;
    play(speaker).map_err(|err| QueueEditError::mutation(err, true))?;
    Ok(add)
}

fn seek_track(speaker: &Speaker, track_no: usize) -> Result<(), String> {
    av(
        speaker,
        "Seek",
        &format!("<InstanceID>0</InstanceID><Unit>TRACK_NR</Unit><Target>{track_no}</Target>"),
    )?;
    Ok(())
}

pub fn play(speaker: &Speaker) -> Result<(), String> {
    av(
        speaker,
        "Play",
        "<InstanceID>0</InstanceID><Speed>1</Speed>",
    )?;
    Ok(())
}

/// Points the speaker at Rustonos's live PC-audio stream and starts it. `closing` is set during
/// application shutdown; expected network errors at that point are not logged as command failures.
pub fn play_stream(
    speaker: &Speaker,
    url: &str,
    closing: &AtomicBool,
) -> Result<(), String> {
    if closing.load(Ordering::Acquire) {
        return Err("application is shutting down".into());
    }
    let agent = slow_agent();
    logging::push(format!(
        "Sonos {}: SetAVTransportURI {}",
        speaker.room, url
    ));
    // Empty metadata is what Sonos reliably plays a WAV stream from a plain HTTP URI with.
    if let Err(err) = av_with(
        &agent,
        speaker,
        "SetAVTransportURI",
        &format!(
            "<InstanceID>0</InstanceID><CurrentURI>{}</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
            escape_xml(url)
        ),
    ) {
        if !closing.load(Ordering::Acquire) {
            logging::push(format!(
                "Sonos {}: SetAVTransportURI failed: {err}",
                speaker.room
            ));
        }
        return Err(err);
    }
    if closing.load(Ordering::Acquire) {
        return Err("application is shutting down".into());
    }
    logging::push(format!(
        "Sonos {}: SetAVTransportURI accepted, sending Play",
        speaker.room
    ));
    match av_with(
        &agent,
        speaker,
        "Play",
        "<InstanceID>0</InstanceID><Speed>1</Speed>",
    ) {
        Ok(_) => {
            if !closing.load(Ordering::Acquire) {
                logging::push(format!("Sonos {}: Play accepted", speaker.room));
            }
            Ok(())
        }
        Err(err) => {
            if closing.load(Ordering::Acquire) {
                return Err(err);
            }
            // Sonos may stop answering Play until it has opened and buffered the stream.
            let state = av(speaker, "GetTransportInfo", "<InstanceID>0</InstanceID>")
                .ok()
                .and_then(|info| text_of(&info, "CurrentTransportState"))
                .unwrap_or_default();
            logging::push(format!(
                "Sonos {}: Play failed ({err}); transport state={state:?}",
                speaker.room
            ));
            if is_stream_transport(&state) {
                Ok(())
            } else {
                Err(err)
            }
        }
    }
}

fn is_stream_transport(state: &str) -> bool {
    state == "PLAYING" || state == "TRANSITIONING"
}

pub fn pause(speaker: &Speaker) -> Result<(), String> {
    av(speaker, "Pause", "<InstanceID>0</InstanceID>")?;
    Ok(())
}

pub fn next(speaker: &Speaker) -> Result<(), String> {
    av(speaker, "Next", "<InstanceID>0</InstanceID>")?;
    Ok(())
}

pub fn previous(speaker: &Speaker) -> Result<(), String> {
    av(speaker, "Previous", "<InstanceID>0</InstanceID>")?;
    Ok(())
}

pub fn stop(speaker: &Speaker) -> Result<(), String> {
    av(speaker, "Stop", "<InstanceID>0</InstanceID>")?;
    Ok(())
}

/// Empties the speaker's queue.
pub fn av_clear(speaker: &Speaker) -> Result<(), String> {
    av(
        speaker,
        "RemoveAllTracksFromQueue",
        "<InstanceID>0</InstanceID>",
    )?;
    Ok(())
}

pub fn seek_seconds(speaker: &Speaker, secs: u32) -> Result<(), String> {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    av(
        speaker,
        "Seek",
        &format!(
            "<InstanceID>0</InstanceID><Unit>REL_TIME</Unit><Target>{h}:{m:02}:{s:02}</Target>"
        ),
    )?;
    Ok(())
}

pub fn set_volume(speaker: &Speaker, volume: f32) -> Result<(), String> {
    let v = (volume.clamp(0.0, 1.0) * 100.0).round() as u32;
    rc(
        speaker,
        "SetVolume",
        &format!(
            "<InstanceID>0</InstanceID><Channel>Master</Channel><DesiredVolume>{v}</DesiredVolume>"
        ),
    )?;
    Ok(())
}

fn didl(track: &Track, url: &str) -> String {
    let mime = content_type(&track.ext);
    let duration = {
        let h = track.secs / 3600;
        let m = (track.secs % 3600) / 60;
        let s = track.secs % 60;
        format!("{h}:{m:02}:{s:02}")
    };
    format!(
        "<DIDL-Lite xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\" xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\">\
         <item id=\"rustonos-{}\" parentID=\"0\" restricted=\"1\">\
         <dc:title>{}</dc:title><dc:creator>{}</dc:creator><upnp:artist>{}</upnp:artist><upnp:album>{}</upnp:album>\
         <upnp:class>object.item.audioItem.musicTrack</upnp:class>\
         <res protocolInfo=\"http-get:*:{mime}:DLNA.ORG_OP=01;DLNA.ORG_FLAGS=01700000000000000000000000000000\" duration=\"{duration}\">{}</res>\
         </item></DIDL-Lite>",
        track.id,
        escape_xml(&track.title),
        escape_xml(&track.artist),
        escape_xml(&track.artist),
        escape_xml(&track.album),
        escape_xml(url),
    )
}

fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

fn parse_duration(text: &str) -> u32 {
    let mut total = 0u32;
    let mut parts = 0;
    for part in text.trim().split(':') {
        let Ok(n) = part.parse::<u32>() else {
            return 0;
        };
        total = total.saturating_mul(60).saturating_add(n);
        parts += 1;
    }
    if parts == 0 { 0 } else { total }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESC: &str = r#"<?xml version="1.0"?>
    <root xmlns="urn:schemas-upnp-org:device-1-0">
      <device>
        <deviceType>urn:schemas-upnp-org:device:ZonePlayer:1</deviceType>
        <roomName>Living Room</roomName>
        <modelName>Sonos One</modelName>
        <UDN>uuid:RINCON_000E58A9B7A401400</UDN>
        <serviceList>
          <service>
            <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
            <controlURL>/MediaRenderer/AVTransport/Control</controlURL>
          </service>
          <service>
            <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
            <controlURL>/MediaRenderer/RenderingControl/Control</controlURL>
          </service>
        </serviceList>
      </device>
    </root>"#;

    #[test]
    fn description_gives_room_and_control_urls() {
        let sp =
            parse_description("http://192.168.1.30:1400/xml/device_description.xml", DESC).unwrap();
        assert_eq!(sp.room, "Living Room");
        assert_eq!(sp.model, "Sonos One");
        assert_eq!(
            sp.av_control,
            "http://192.168.1.30:1400/MediaRenderer/AVTransport/Control"
        );
        assert_eq!(
            sp.rc_control,
            "http://192.168.1.30:1400/MediaRenderer/RenderingControl/Control"
        );
        assert_eq!(sp.id, "uuid:RINCON_000E58A9B7A401400");
    }

    #[test]
    fn group_rendering_control_does_not_replace_rendering_control() {
        let xml = DESC.replace(
            "</serviceList>",
            r#"  <service>
            <serviceType>urn:schemas-upnp-org:service:GroupRenderingControl:1</serviceType>
            <controlURL>/MediaRenderer/GroupRenderingControl/Control</controlURL>
          </service>
        </serviceList>"#,
        );
        let sp =
            parse_description("http://192.168.1.30:1400/xml/device_description.xml", &xml).unwrap();
        assert_eq!(
            sp.rc_control,
            "http://192.168.1.30:1400/MediaRenderer/RenderingControl/Control"
        );
    }

    #[test]
    fn queue_uri_uses_bare_rincon_id() {
        assert_eq!(
            queue_uri("uuid:RINCON_000E58A9B7A401400"),
            "x-rincon-queue:RINCON_000E58A9B7A401400#0"
        );
        assert_eq!(
            queue_uri("RINCON_000E58A9B7A401400"),
            "x-rincon-queue:RINCON_000E58A9B7A401400#0"
        );
    }

    #[test]
    fn one_track_play_queue_uses_real_sonos_queue_sequence() {
        let track = test_track(7);
        let (speaker, worker) = mock_speaker(vec![
            empty_soap_response("RemoveAllTracksFromQueue"),
            queue_add_response(1, 1),
            empty_soap_response("SetAVTransportURI"),
            empty_soap_response("Seek"),
            empty_soap_response("Play"),
        ]);

        play_queue(
            &speaker,
            std::slice::from_ref(&track),
            &[media_url(7)],
            0,
        )
        .unwrap();

        let requests = worker.join().unwrap();
        assert_eq!(
            actions(&requests),
            vec![
                "RemoveAllTracksFromQueue",
                "AddURIToQueue",
                "SetAVTransportURI",
                "Seek",
                "Play",
            ]
        );
        assert!(
            requests[1]
                .body
                .contains("<EnqueuedURI>http://192.168.1.2:5555/media/7.mp3?rustonos=1</EnqueuedURI>"),
            "{}",
            requests[1].body
        );
        assert!(
            requests[2]
                .body
                .contains("<CurrentURI>x-rincon-queue:RINCON_TEST#0</CurrentURI>"),
            "{}",
            requests[2].body
        );
        assert!(
            requests[3]
                .body
                .contains("<Unit>TRACK_NR</Unit><Target>1</Target>"),
            "{}",
            requests[3].body
        );
    }

    #[test]
    fn didl_metadata_reads_back() {
        let track = Track {
            id: 7,
            path: "x.mp3".into(),
            title: "Blue & Green".into(),
            artist: "A <B>".into(),
            album: "LP".into(),
            secs: 181,
            ext: "mp3".into(),
            cover_id: None,
            remote_url: None,
            added_at: 0,
        };
        let xml = didl(&track, "http://192.168.1.2:5555/media/7.mp3");
        let raw = text_of(&format!("<x>{}</x>", escape_xml(&xml)), "DIDL-Lite");
        assert!(raw.is_none(), "an escaped DIDL is text, not a DIDL element");
        let (title, artist, album) = parse_didl(&xml);
        assert_eq!(title, "Blue & Green");
        assert_eq!(artist, "A <B>");
        assert_eq!(album, "LP");
        assert_eq!(parse_rustonos_track_id("", &xml), Some(7));
        assert!(xml.contains("duration=\"0:03:01\""));
        assert!(
            xml.contains(
                "protocolInfo=\"http-get:*:audio/mpeg:DLNA.ORG_OP=01;DLNA.ORG_FLAGS=01700000000000000000000000000000\""
            )
        );
    }

    #[test]
    fn rustonos_track_id_survives_rewritten_metadata_and_rejects_external_urls() {
        let url = "http://192.168.1.2:5555/media/42.mp3?rustonos=1";
        let rewritten = format!(
            "<DIDL-Lite><item id=\"Q:0/1\"><res>{url}</res></item></DIDL-Lite>"
        );
        assert_eq!(
            parse_rustonos_track_id("x-rincon-queue:RINCON_TEST#0", &rewritten),
            Some(42)
        );
        assert_eq!(parse_rustonos_track_id(url, "NOT_IMPLEMENTED"), Some(42));
        assert_eq!(
            parse_rustonos_track_id("http://other.test/media/42.mp3", ""),
            None
        );
        assert_eq!(parse_rustonos_track_id("x-rincon-queue:TEST#0", ""), None);
    }

    #[test]
    fn stream_play_accepts_playing_and_transitioning_after_timeout() {
        assert!(is_stream_transport("PLAYING"));
        assert!(is_stream_transport("TRANSITIONING"));
        assert!(!is_stream_transport("STOPPED"));
        assert!(!is_stream_transport(""));
    }

    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration("0:03:01"), 181);
        assert_eq!(parse_duration("12:34"), 754);
        assert_eq!(parse_duration("NOT_IMPLEMENTED"), 0);
        assert_eq!(parse_duration(""), 0);
    }

    #[derive(Debug)]
    struct SoapRequest {
        action: String,
        body: String,
    }

    fn test_track(id: u64) -> Track {
        Track {
            id,
            path: format!("{id}.mp3").into(),
            title: format!("Track {id}"),
            artist: "Artist".into(),
            album: "Album".into(),
            secs: 181,
            ext: "mp3".into(),
            cover_id: None,
            remote_url: None,
            added_at: 0,
        }
    }

    fn media_url(id: u64) -> String {
        format!("http://192.168.1.2:5555/media/{id}.mp3?rustonos=1")
    }

    fn soap_response(action: &str, fields: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" xmlns:u=\"{AV}\">\
             <s:Body><u:{action}Response>{fields}</u:{action}Response></s:Body></s:Envelope>"
        )
    }

    fn empty_soap_response(action: &str) -> String {
        soap_response(action, "")
    }

    fn transport_response(state: &str) -> String {
        soap_response(
            "GetTransportInfo",
            &format!("<CurrentTransportState>{state}</CurrentTransportState>"),
        )
    }

    fn position_response(track: &Track, track_uri: &str, track_no: u32, rel_time: &str) -> String {
        let metadata = escape_xml(&didl(track, &media_url(track.id)));
        soap_response(
            "GetPositionInfo",
            &format!(
                "<Track>{track_no}</Track><TrackURI>{}</TrackURI>\
                 <TrackMetaData>{metadata}</TrackMetaData><RelTime>{rel_time}</RelTime>\
                 <TrackDuration>0:03:01</TrackDuration>",
                escape_xml(track_uri)
            ),
        )
    }

    fn queue_add_response(first_track: u32, new_queue_length: u32) -> String {
        soap_response(
            "AddURIToQueue",
            &format!(
                "<FirstTrackNumberEnqueued>{first_track}</FirstTrackNumberEnqueued>\
                 <NewQueueLength>{new_queue_length}</NewQueueLength>"
            ),
        )
    }

    fn media_info_with_uri(current_uri: &str, queue_length: u32) -> String {
        soap_response(
            "GetMediaInfo",
            &format!(
                "<CurrentURI>{}</CurrentURI><NrTracks>{queue_length}</NrTracks>",
                escape_xml(current_uri)
            ),
        )
    }

    fn media_info_response(speaker_id: &str, queue_length: u32) -> String {
        media_info_with_uri(&queue_uri(speaker_id), queue_length)
    }

    fn volume_response(volume: u32) -> String {
        soap_response(
            "GetVolume",
            &format!("<CurrentVolume>{volume}</CurrentVolume>"),
        )
    }

    fn request_action(body: &str) -> String {
        let doc = roxmltree::Document::parse(body).unwrap();
        doc.descendants()
            .find(|node| node.has_tag_name("Body"))
            .and_then(|body| body.children().find(|node| node.is_element()))
            .map(|node| node.tag_name().name().to_string())
            .unwrap()
    }

    fn mock_speaker(
        responses: Vec<String>,
    ) -> (Speaker, std::thread::JoinHandle<Vec<SoapRequest>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .unwrap();
        let worker = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for response in responses {
                let mut request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .expect("timed out waiting for a SOAP request");
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let action = request_action(&body);
                let content_type =
                    tiny_http::Header::from_bytes("Content-Type", "text/xml; charset=\"utf-8\"")
                        .unwrap();
                request
                    .respond(tiny_http::Response::from_string(response).with_header(content_type))
                    .unwrap();
                requests.push(SoapRequest { action, body });
            }
            requests
        });
        let speaker = Speaker {
            id: "uuid:RINCON_TEST".into(),
            room: "Test".into(),
            model: "Sonos".into(),
            av_control: format!("http://127.0.0.1:{port}/av"),
            rc_control: format!("http://127.0.0.1:{port}/rc"),
        };
        (speaker, worker)
    }

    fn actions(requests: &[SoapRequest]) -> Vec<&str> {
        requests
            .iter()
            .map(|request| request.action.as_str())
            .collect()
    }

    #[test]
    fn queue_append_uses_enqueue_as_next_zero_without_starting_playback() {
        let current = test_track(7);
        let added = test_track(8);
        let queue_uri = queue_uri("uuid:RINCON_TEST");
        let (speaker, worker) = mock_speaker(vec![
            transport_response("PLAYING"),
            position_response(&current, &queue_uri, 3, "0:00:12"),
            media_info_response("uuid:RINCON_TEST", 4),
            queue_add_response(4, 5),
        ]);

        let add = add_to_queue(
            &speaker,
            7,
            3,
            &added,
            &media_url(8),
            QueueInsert::End,
            4,
            5,
        )
        .unwrap();

        assert_eq!(
            add,
            QueueAdd {
                first_track: Some(4),
                new_queue_length: Some(5),
            }
        );
        let requests = worker.join().unwrap();
        assert_eq!(
            actions(&requests),
            vec![
                "GetTransportInfo",
                "GetPositionInfo",
                "GetMediaInfo",
                "AddURIToQueue",
            ]
        );
        let addition = &requests[3].body;
        assert!(addition.contains("<EnqueueAsNext>0</EnqueueAsNext>"), "{addition}");
        assert!(
            addition.contains("<DesiredFirstTrackNumberEnqueued>0</DesiredFirstTrackNumberEnqueued>"),
            "{addition}"
        );
        assert!(!requests.iter().any(|request| {
            matches!(request.action.as_str(), "SetAVTransportURI" | "Play")
        }));
    }

    #[test]
    fn queue_next_inserts_after_current_track_by_position() {
        let current = test_track(7);
        let added = test_track(8);
        let queue_uri = queue_uri("uuid:RINCON_TEST");
        let (speaker, worker) = mock_speaker(vec![
            transport_response("PLAYING"),
            position_response(&current, &queue_uri, 3, "0:00:12"),
            media_info_response("uuid:RINCON_TEST", 4),
            queue_add_response(4, 5),
        ]);

        let add = add_to_queue(
            &speaker,
            7,
            3,
            &added,
            &media_url(8),
            QueueInsert::At(4),
            4,
            5,
        )
        .unwrap();

        assert_eq!(add.first_track, Some(4));
        assert_eq!(add.new_queue_length, Some(5));
        let requests = worker.join().unwrap();
        assert_eq!(
            actions(&requests),
            vec![
                "GetTransportInfo",
                "GetPositionInfo",
                "GetMediaInfo",
                "AddURIToQueue",
            ]
        );
        let addition = &requests[3].body;
        assert!(addition.contains("<EnqueueAsNext>0</EnqueueAsNext>"), "{addition}");
        assert!(
            addition.contains("<DesiredFirstTrackNumberEnqueued>4</DesiredFirstTrackNumberEnqueued>"),
            "{addition}"
        );
    }

    #[test]
    fn start_queue_with_one_track_clears_adds_seeks_and_plays() {
        let track = test_track(7);
        let (speaker, worker) = mock_speaker(vec![
            transport_response("STOPPED"),
            position_response(&track, "", 0, "0:00:00"),
            media_info_with_uri("", 0),
            empty_soap_response("RemoveAllTracksFromQueue"),
            queue_add_response(1, 1),
            empty_soap_response("SetAVTransportURI"),
            empty_soap_response("Seek"),
            empty_soap_response("Play"),
        ]);

        let add = start_queue(
            &speaker,
            &track,
            &media_url(7),
            &AtomicBool::new(false),
        )
        .unwrap();

        assert_eq!(
            add,
            QueueAdd {
                first_track: Some(1),
                new_queue_length: Some(1),
            }
        );
        let requests = worker.join().unwrap();
        assert_eq!(
            actions(&requests),
            vec![
                "GetTransportInfo",
                "GetPositionInfo",
                "GetMediaInfo",
                "RemoveAllTracksFromQueue",
                "AddURIToQueue",
                "SetAVTransportURI",
                "Seek",
                "Play",
            ]
        );
        assert!(
            requests[4]
                .body
                .contains("<DesiredFirstTrackNumberEnqueued>1</DesiredFirstTrackNumberEnqueued>"),
            "{}",
            requests[4].body
        );
        assert!(
            requests[5]
                .body
                .contains("<CurrentURI>x-rincon-queue:RINCON_TEST#0</CurrentURI>"),
            "{}",
            requests[5].body
        );
        assert!(
            requests[6].body.contains("<Unit>TRACK_NR</Unit><Target>1</Target>"),
            "{}",
            requests[6].body
        );
    }

    #[test]
    fn adding_to_one_track_queue_uses_one_add_uri_for_end_and_next() {
        let current = test_track(7);
        let added = test_track(8);
        let queue_uri = queue_uri("uuid:RINCON_TEST");
        for (insert, desired) in [(QueueInsert::End, "0"), (QueueInsert::At(2), "2")] {
            let (speaker, worker) = mock_speaker(vec![
                transport_response("PLAYING"),
                position_response(&current, &queue_uri, 1, "0:00:12"),
                media_info_response("uuid:RINCON_TEST", 1),
                queue_add_response(2, 2),
            ]);

            let add = add_to_queue(
                &speaker,
                7,
                1,
                &added,
                &media_url(8),
                insert,
                2,
                2,
            )
            .unwrap();

            assert_eq!(add.first_track, Some(2));
            assert_eq!(add.new_queue_length, Some(2));
            let requests = worker.join().unwrap();
            assert_eq!(
                actions(&requests),
                vec![
                    "GetTransportInfo",
                    "GetPositionInfo",
                    "GetMediaInfo",
                    "AddURIToQueue",
                ]
            );
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| request.action == "AddURIToQueue")
                    .count(),
                1
            );
            assert!(
                requests[3]
                    .body
                    .contains("<EnqueueAsNext>0</EnqueueAsNext>"),
                "{}",
                requests[3].body
            );
            assert!(
                requests[3].body.contains(&format!(
                    "<DesiredFirstTrackNumberEnqueued>{desired}</DesiredFirstTrackNumberEnqueued>"
                )),
                "{}",
                requests[3].body
            );
            for forbidden in [
                "Pause",
                "Seek",
                "SetAVTransportURI",
                "Play",
                "RemoveAllTracksFromQueue",
            ] {
                assert!(
                    !requests.iter().any(|request| request.action == forbidden),
                    "unexpected {forbidden}"
                );
            }
        }
    }

    #[test]
    fn play_queue_track_reorders_selected_row_then_seeks_and_plays() {
        let current = test_track(7);
        let queue_uri = queue_uri("uuid:RINCON_TEST");
        let (speaker, worker) = mock_speaker(vec![
            transport_response("PLAYING"),
            position_response(&current, &queue_uri, 2, "0:00:12"),
            media_info_response("uuid:RINCON_TEST", 3),
            empty_soap_response("ReorderTracksInQueue"),
            empty_soap_response("Seek"),
            empty_soap_response("Play"),
        ]);

        play_queue_track(&speaker, 7, 2, 3, 2, true, &AtomicBool::new(false)).unwrap();

        let requests = worker.join().unwrap();
        assert_eq!(
            actions(&requests),
            vec![
                "GetTransportInfo",
                "GetPositionInfo",
                "GetMediaInfo",
                "ReorderTracksInQueue",
                "Seek",
                "Play",
            ]
        );
        let reorder = &requests[3].body;
        assert!(
            reorder.contains(
                "<InstanceID>0</InstanceID><StartingIndex>3</StartingIndex>\
                 <NumberOfTracks>1</NumberOfTracks><InsertBefore>1</InsertBefore><UpdateID></UpdateID>"
            ),
            "{reorder}"
        );
        assert!(
            requests[4]
                .body
                .contains("<Unit>TRACK_NR</Unit><Target>1</Target>"),
            "{}",
            requests[4].body
        );
    }

    #[test]
    fn play_queue_track_on_current_row_only_seeks_and_plays() {
        let current = test_track(7);
        let queue_uri = queue_uri("uuid:RINCON_TEST");
        let (speaker, worker) = mock_speaker(vec![
            transport_response("PLAYING"),
            position_response(&current, &queue_uri, 2, "0:00:12"),
            media_info_response("uuid:RINCON_TEST", 3),
            empty_soap_response("Seek"),
            empty_soap_response("Play"),
        ]);

        play_queue_track(&speaker, 7, 2, 3, 1, false, &AtomicBool::new(false)).unwrap();

        let requests = worker.join().unwrap();
        assert_eq!(
            actions(&requests),
            vec![
                "GetTransportInfo",
                "GetPositionInfo",
                "GetMediaInfo",
                "Seek",
                "Play",
            ]
        );
        assert!(
            requests[3]
                .body
                .contains("<Unit>TRACK_NR</Unit><Target>2</Target>"),
            "{}",
            requests[3].body
        );
    }

    #[test]
    fn rejected_reorder_is_reported_as_possibly_changing_the_queue() {
        let current = test_track(7);
        let queue_uri = queue_uri("uuid:RINCON_TEST");
        let responses = vec![
            transport_response("PLAYING"),
            position_response(&current, &queue_uri, 2, "0:00:12"),
            media_info_response("uuid:RINCON_TEST", 3),
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\">\
             <s:Body><s:Fault><detail><UPnPError>\
             <errorCode>712</errorCode><errorDescription>Reorder rejected</errorDescription>\
             </UPnPError></detail></s:Fault></s:Body></s:Envelope>"
                .to_string(),
        ];
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .unwrap();
        let worker = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (index, response) in responses.into_iter().enumerate() {
                let mut request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .expect("timed out waiting for a SOAP request");
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let action = request_action(&body);
                let content_type =
                    tiny_http::Header::from_bytes("Content-Type", "text/xml; charset=\"utf-8\"")
                        .unwrap();
                let mut reply =
                    tiny_http::Response::from_string(response).with_header(content_type);
                if index == 3 {
                    reply = reply.with_status_code(500);
                }
                request.respond(reply).unwrap();
                requests.push(SoapRequest { action, body });
            }
            requests
        });
        let speaker = Speaker {
            id: "uuid:RINCON_TEST".into(),
            room: "Test".into(),
            model: "Sonos".into(),
            av_control: format!("http://127.0.0.1:{port}/av"),
            rc_control: format!("http://127.0.0.1:{port}/rc"),
        };

        let error =
            play_queue_track(&speaker, 7, 2, 3, 2, true, &AtomicBool::new(false)).unwrap_err();

        assert!(error.may_have_changed);
        assert!(error.message.contains("Reorder rejected"), "{}", error.message);
        let requests = worker.join().unwrap();
        let actions = actions(&requests);
        assert_eq!(actions.last().copied(), Some("ReorderTracksInQueue"));
    }

    #[test]
    fn status_uses_media_current_uri_for_queue_mode() {
        let track = test_track(7);
        let (speaker, worker) = mock_speaker(vec![
            transport_response("PLAYING"),
            position_response(&track, &media_url(7), 1, "0:00:12"),
            media_info_response("uuid:RINCON_TEST", 2),
            volume_response(42),
        ]);

        let playback = status(&speaker).unwrap();

        assert_eq!(playback.transport, TransportKind::SonosQueue);
        assert_eq!(playback.rustonos_track_id, Some(7));
        assert!((playback.volume - 0.42).abs() < 1e-6);
        let requests = worker.join().unwrap();
        assert_eq!(
            actions(&requests),
            vec![
                "GetTransportInfo",
                "GetPositionInfo",
                "GetMediaInfo",
                "GetVolume",
            ]
        );
    }

    #[test]
    fn stale_queue_preflight_does_not_mutate_the_speaker() {
        let current = test_track(7);
        let queue_uri = queue_uri("uuid:RINCON_TEST");
        let (speaker, worker) = mock_speaker(vec![
            transport_response("PLAYING"),
            position_response(&current, &queue_uri, 9, "0:00:12"),
            media_info_response("uuid:RINCON_TEST", 4),
        ]);

        let error = add_to_queue(
            &speaker,
            7,
            3,
            &test_track(8),
            &media_url(8),
            QueueInsert::End,
            4,
            5,
        )
        .unwrap_err();

        assert!(!error.may_have_changed);
        let requests = worker.join().unwrap();
        assert_eq!(
            actions(&requests),
            vec!["GetTransportInfo", "GetPositionInfo", "GetMediaInfo"]
        );
    }

    #[test]
    fn queue_length_mismatch_does_not_add_a_track() {
        let current = test_track(7);
        let queue_uri = queue_uri("uuid:RINCON_TEST");
        let (speaker, worker) = mock_speaker(vec![
            transport_response("PLAYING"),
            position_response(&current, &queue_uri, 3, "0:00:12"),
            media_info_response("uuid:RINCON_TEST", 3),
        ]);

        let error = add_to_queue(
            &speaker,
            7,
            3,
            &test_track(8),
            &media_url(8),
            QueueInsert::End,
            5,
            5,
        )
        .unwrap_err();

        assert!(!error.may_have_changed);
        let requests = worker.join().unwrap();
        assert_eq!(
            actions(&requests),
            vec!["GetTransportInfo", "GetPositionInfo", "GetMediaInfo"]
        );
        assert!(!requests.iter().any(|request| request.action == "AddURIToQueue"));
    }

    #[test]
    fn transport_kind_distinguishes_queue_direct_and_unknown() {
        let speaker = Speaker {
            id: "uuid:RINCON_TEST".into(),
            room: "Test".into(),
            model: "Sonos".into(),
            av_control: "http://127.0.0.1/av".into(),
            rc_control: "http://127.0.0.1/rc".into(),
        };
        assert_eq!(transport_kind(&speaker, ""), TransportKind::Unknown);
        assert_eq!(
            transport_kind(&speaker, "x-rincon-queue:RINCON_TEST#0"),
            TransportKind::SonosQueue
        );
        assert_eq!(
            transport_kind(&speaker, "http://192.168.1.2:5555/media/7.mp3?rustonos=1"),
            TransportKind::Direct
        );
        assert_eq!(
            transport_kind(&speaker, "x-rincon-queue:RINCON_OTHER#0"),
            TransportKind::Direct
        );
    }
}
