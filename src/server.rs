//! Tiny local HTTP server that Sonos pulls audio from.
//!
//! Sonos cannot read files from the PC directly: it fetches an `http://<lan-ip>:<port>/media/…`
//! URL. This server maps stable track ids to files and answers `GET`/`HEAD` with byte-range
//! support so seeking works on the speaker.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::thread;

use tiny_http::{Header, Method, Response, Server, StatusCode};

use crate::desktop::AudioStream;
use crate::library::content_type;
use crate::model::Track;

#[derive(Clone)]
pub struct MediaServer {
    port: u16,
    ip: String,
    files: Arc<Mutex<HashMap<u64, (std::path::PathBuf, String)>>>,
    stream: Arc<AudioStream>,
}

impl MediaServer {
    pub fn start() -> Result<Self, String> {
        let server = Server::http(SocketAddr::from(([0, 0, 0, 0], 0)))
            .map_err(|e| format!("Media server could not bind: {e}"))?;
        let port = server
            .server_addr()
            .to_ip()
            .map(|a| a.port())
            .ok_or_else(|| "Media server has no TCP address".to_string())?;
        let files: Arc<Mutex<HashMap<u64, (std::path::PathBuf, String)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stream = Arc::new(AudioStream::new());
        let worker = files.clone();
        let worker_stream = Arc::clone(&stream);
        thread::Builder::new()
            .name("rustonos-media".into())
            .spawn(move || {
                for request in server.incoming_requests() {
                    let worker = worker.clone();
                    let stream = Arc::clone(&worker_stream);
                    // Range responses stream from disk; a dead client just ends this thread.
                    let _ = thread::Builder::new()
                        .name("rustonos-media-req".into())
                        .spawn(move || handle(request, &worker, &stream));
                }
            })
            .map_err(|e| format!("Media server thread failed: {e}"))?;

        let ip = local_ipv4().to_string();
        Ok(Self {
            port,
            ip,
            files,
            stream,
        })
    }

    pub fn register(&self, tracks: &[Track]) {
        if let Ok(mut files) = self.files.lock() {
            for t in tracks {
                files.insert(t.id, (t.path.clone(), t.ext.clone()));
            }
        }
    }

    pub fn url_for(&self, track: &Track) -> String {
        format!(
            "http://{}:{}/media/{}.{}",
            self.ip, self.port, track.id, track.ext
        )
    }

    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.ip, self.port)
    }

    /// Live desktop-audio buffer served at `/stream.wav`.
    pub fn stream(&self) -> Arc<AudioStream> {
        Arc::clone(&self.stream)
    }

    pub fn stream_url(&self) -> String {
        format!("{}/stream.wav", self.base_url())
    }
}

fn handle(
    request: tiny_http::Request,
    files: &Mutex<HashMap<u64, (std::path::PathBuf, String)>>,
    stream: &Arc<AudioStream>,
) {
    let head = request.method() == &Method::Head;
    if request.method() != &Method::Get && !head {
        let _ = request.respond(Response::empty(StatusCode(405)));
        return;
    }
    let path = request.url().split('?').next().unwrap_or("");
    if path == "/stream.wav" {
        handle_stream(request, stream, head);
        return;
    }
    let Some(rest) = path.strip_prefix("/media/") else {
        let _ = request.respond(Response::empty(StatusCode(404)));
        return;
    };
    let id_text = rest.split('.').next().unwrap_or("");
    let Ok(id) = id_text.parse::<u64>() else {
        let _ = request.respond(Response::empty(StatusCode(404)));
        return;
    };
    let entry = files.lock().ok().and_then(|f| f.get(&id).cloned());
    let Some((file_path, ext)) = entry else {
        let _ = request.respond(Response::empty(StatusCode(404)));
        return;
    };
    let Ok(meta) = std::fs::metadata(&file_path) else {
        let _ = request.respond(Response::empty(StatusCode(404)));
        return;
    };
    let total = meta.len();
    if total == 0 {
        let _ = request.respond(Response::empty(StatusCode(404)));
        return;
    }

    let mime = content_type(&ext).to_string();
    let range = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.as_str().trim().to_string());

    let (status, start, len) = match range.as_deref().and_then(|r| parse_range(r, total)) {
        Some((start, len)) => (206u16, start, len),
        None if range.is_some() => {
            let mut response = Response::empty(StatusCode(416));
            if let Ok(h) = Header::from_bytes(&b"Content-Range"[..], format!("bytes */{total}")) {
                response.add_header(h);
            }
            let _ = request.respond(response);
            return;
        }
        None => (200u16, 0, total),
    };

    let mut headers = Vec::new();
    let mut push = |name: &[u8], value: String| {
        if let Ok(h) = Header::from_bytes(name, value) {
            headers.push(h);
        }
    };
    push(b"Content-Type", mime);
    push(b"Accept-Ranges", "bytes".into());
    if status == 206 {
        push(
            b"Content-Range",
            format!("bytes {}-{}/{}", start, start + len - 1, total),
        );
    }
    push(b"transferMode.dlna.org", "Streaming".into());
    push(
        b"contentFeatures.dlna.org",
        "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000".into(),
    );
    push(b"Cache-Control", "no-store".into());

    if head {
        // tiny_http drops the body for HEAD but still emits Content-Length from `Some(len)`.
        let response = Response::new(
            StatusCode(status),
            headers,
            std::io::empty(),
            Some(len as usize),
            None,
        );
        let _ = request.respond(response);
        return;
    }

    let Ok(mut file) = File::open(&file_path) else {
        let _ = request.respond(Response::empty(StatusCode(404)));
        return;
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        let _ = request.respond(Response::empty(StatusCode(500)));
        return;
    }
    let reader = file.take(len);
    let response = Response::new(
        StatusCode(status),
        headers,
        reader,
        Some(len as usize),
        None,
    );
    let _ = request.respond(response);
}

fn handle_stream(request: tiny_http::Request, stream: &Arc<AudioStream>, head: bool) {
    if head {
        if !stream.is_active() {
            let _ = request.respond(Response::empty(StatusCode(404)));
            return;
        }
    } else {
        let Some(reader) = stream.subscribe() else {
            let _ = request.respond(Response::empty(StatusCode(404)));
            return;
        };
        let headers = stream_headers();
        let response = Response::new(StatusCode(200), headers, reader, None, None);
        let _ = request.respond(response);
        return;
    }

    let response = Response::new(
        StatusCode(200),
        stream_headers(),
        std::io::empty(),
        None,
        None,
    );
    let _ = request.respond(response);
}

fn stream_headers() -> Vec<Header> {
    let mut headers = Vec::new();
    let mut push = |name: &[u8], value: &str| {
        if let Ok(h) = Header::from_bytes(name, value) {
            headers.push(h);
        }
    };
    push(b"Content-Type", "audio/wav");
    push(b"transferMode.dlna.org", "Streaming");
    push(
        b"contentFeatures.dlna.org",
        "DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000",
    );
    push(b"Cache-Control", "no-store");
    headers
}

/// Parses `bytes=a-b`, `bytes=a-` or `bytes=-n` against `total`.
fn parse_range(header: &str, total: u64) -> Option<(u64, u64)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let spec = spec.split(',').next()?.trim();
    let (a, b) = spec.split_once('-')?;
    if a.is_empty() {
        let suffix: u64 = b.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let len = suffix.min(total);
        return Some((total - len, len));
    }
    let start: u64 = a.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if b.trim().is_empty() {
        total - 1
    } else {
        b.trim().parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end - start + 1))
}

/// Best LAN IPv4 address to hand to speakers.
fn local_ipv4() -> IpAddr {
    let mut fallback = None;
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for iface in interfaces {
            let IpAddr::V4(v4) = iface.ip() else { continue };
            if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() {
                continue;
            }
            // Prefer private ranges; those are what a home LAN uses.
            if v4.is_private() {
                return IpAddr::V4(v4);
            }
            fallback.get_or_insert(v4);
        }
    }
    if let Some(v4) = fallback {
        return IpAddr::V4(v4);
    }
    // No interface list: ask the routing table which source address it would use.
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(SocketAddr::V4(addr)) = sock.local_addr() {
                return IpAddr::V4(*addr.ip());
            }
        }
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_parse_for_seeking() {
        assert_eq!(parse_range("bytes=0-", 100), Some((0, 100)));
        assert_eq!(parse_range("bytes=10-19", 100), Some((10, 10)));
        assert_eq!(parse_range("bytes=90-200", 100), Some((90, 10)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 10)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use std::io::Write as _;
    use std::net::TcpStream;

    fn request(port: u16, raw: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn serves_full_and_ranged_audio_with_dlna_headers() {
        let server = MediaServer::start().unwrap();
        let path = std::env::temp_dir().join(format!("rustonos-test-{}.mp3", std::process::id()));
        let bytes: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let track = Track {
            id: 4242,
            path: path.clone(),
            title: "Test".into(),
            artist: "Test".into(),
            album: "Test".into(),
            secs: 1,
            ext: "mp3".into(),
        };
        server.register(std::slice::from_ref(&track));

        let head = request(
            server.port,
            "HEAD /media/4242.mp3 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        let lower = head.to_ascii_lowercase();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(lower.contains("content-type: audio/mpeg"), "{head}");
        assert!(lower.contains("accept-ranges: bytes"), "{head}");
        assert!(lower.contains("content-length: 1000"), "{head}");
        assert!(lower.contains("dlna.org_op=01"), "{head}");
        assert_eq!(
            lower.matches("content-length:").count(),
            1,
            "one length header: {head}"
        );

        let part = request(
            server.port,
            "GET /media/4242.mp3 HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=10-19\r\nConnection: close\r\n\r\n",
        );
        assert!(part.starts_with("HTTP/1.1 206"), "{part}");
        let lower = part.to_ascii_lowercase();
        assert!(lower.contains("content-range: bytes 10-19/1000"), "{part}");
        assert!(lower.contains("content-length: 10\r\n"), "{part}");
        let body = &part.as_bytes()[part.as_bytes().len() - 10..];
        assert_eq!(body, &bytes[10..20]);

        let missing = request(
            server.port,
            "GET /media/9999.mp3 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn serves_live_desktop_audio_stream() {
        let server = MediaServer::start().unwrap();
        let stream = server.stream();

        let missing = request(
            server.port,
            "GET /stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");

        let generation = stream.begin();
        stream.push(generation, &[0u8; 64]);
        let closer = {
            let stream = Arc::clone(&stream);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(80));
                stream.end(generation);
            })
        };
        let response = request(
            server.port,
            "GET /stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        closer.join().unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        let lower = response.to_ascii_lowercase();
        assert!(lower.contains("content-type: audio/wav"), "{lower}");
        assert!(lower.contains("dlna.org_op=00"), "{lower}");
        assert!(response.contains("RIFF") && response.contains("WAVE"));
    }
}
