//! Tiny local HTTP server that Sonos pulls audio from.
//!
//! Sonos cannot read files from the PC directly: it fetches an `http://<lan-ip>:<port>/media/…`
//! URL. This server maps stable track ids to files and answers `GET`/`HEAD` with byte-range
//! support so seeking works on the speaker.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tiny_http::{Header, Method, Response, Server, StatusCode};

use crate::desktop::{AudioStream, STREAM_SEND_BUFFER_BYTES};
use crate::library::content_type;
use crate::logging;
use crate::model::Track;
use crate::network;

#[derive(Clone)]
enum MediaEntry {
    Local { path: PathBuf, ext: String },
    /// A remote track (Navidrome) is proxied through this PC so the speaker can reach it and
    /// never needs the server credentials.
    Remote { url: String, ext: String },
}

pub struct MediaServer {
    port: u16,
    stream_port: u16,
    /// Local IPv4 handed to speakers in media/stream URLs; updated from Settings.
    ip: Arc<RwLock<IpAddr>>,
    files: Arc<Mutex<HashMap<u64, MediaEntry>>>,
    stream: Arc<AudioStream>,
    server: Option<Arc<Server>>,
    stream_listener: Option<Arc<TcpListener>>,
    closed: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl MediaServer {
    pub fn start() -> Result<Self, String> {
        let server = Arc::new(
            Server::http(SocketAddr::from(([0, 0, 0, 0], 0)))
                .map_err(|e| format!("Media server could not bind: {e}"))?,
        );
        let port = server
            .server_addr()
            .to_ip()
            .map(|a| a.port())
            .ok_or_else(|| "Media server has no TCP address".to_string())?;
        let files: Arc<Mutex<HashMap<u64, MediaEntry>>> = Arc::new(Mutex::new(HashMap::new()));
        let stream = Arc::new(AudioStream::new());

        // Live audio uses a plain TCP listener instead of tiny_http: Sonos rejects
        // chunked transfer encoding, and tiny_http always chunks responses of unknown length.
        let listener = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], 0)))
            .map_err(|e| format!("Audio stream server could not bind: {e}"))?;
        let stream_port = listener
            .local_addr()
            .map_err(|e| format!("Audio stream server has no TCP address: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Audio stream server could not be made nonblocking: {e}"))?;
        let listener = Arc::new(listener);
        let closed = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();

        let worker = files.clone();
        let worker_server = Arc::clone(&server);
        let worker_closed = Arc::clone(&closed);
        let media_worker = thread::Builder::new()
            .name("rustonos-media".into())
            .spawn(move || {
                for request in worker_server.incoming_requests() {
                    if worker_closed.load(Ordering::Acquire) {
                        break;
                    }
                    let worker = worker.clone();
                    // Range responses stream from disk; a dead client just ends this thread.
                    let _ = thread::Builder::new()
                        .name("rustonos-media-req".into())
                        .spawn(move || handle(request, &worker));
                }
            })
            .map_err(|e| format!("Media server thread failed: {e}"))?;
        workers.push(media_worker);

        let accept_stream = Arc::clone(&stream);
        let accept_listener = Arc::clone(&listener);
        let accept_closed = Arc::clone(&closed);
        let stream_worker = match thread::Builder::new()
            .name("rustonos-stream".into())
            .spawn(move || {
                while !accept_closed.load(Ordering::Acquire) {
                    match accept_listener.accept() {
                        Ok((connection, _)) => {
                            if accept_closed.load(Ordering::Acquire) {
                                break;
                            }
                            let audio = Arc::clone(&accept_stream);
                            let _ = thread::Builder::new()
                                .name("rustonos-stream-conn".into())
                                .spawn(move || serve_stream(connection, &audio));
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(20));
                        }
                    }
                }
            }) {
            Ok(worker) => worker,
            Err(err) => {
                closed.store(true, Ordering::Release);
                server.unblock();
                for worker in workers.drain(..) {
                    let _ = worker.join();
                }
                return Err(format!("Audio stream thread failed: {err}"));
            }
        };
        workers.push(stream_worker);

        let ip = network::choose(&network::interfaces(), None).ip;
        Ok(Self {
            port,
            stream_port,
            ip: Arc::new(RwLock::new(ip)),
            files,
            stream,
            server: Some(server),
            stream_listener: Some(listener),
            closed,
            workers,
        })
    }

    /// Stops accepting new connections and wakes active audio readers. The listener sockets are
    /// released once their accept threads have finished.
    pub fn shutdown(&mut self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let server = self.server.take();
        let listener = self.stream_listener.take();
        if let Some(server) = &server {
            server.unblock();
        }
        self.stream.close();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        drop(server);
        drop(listener);
        wait_for_port_closed(self.port);
        wait_for_port_closed(self.stream_port);
    }

    /// Changes the card IP used in URLs handed to speakers.
    pub fn set_ip(&self, ip: IpAddr) {
        match self.ip.write() {
            Ok(mut current) => *current = ip,
            Err(poisoned) => *poisoned.into_inner() = ip,
        }
    }

    fn current_ip(&self) -> IpAddr {
        match self.ip.read() {
            Ok(ip) => *ip,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    pub fn register(&self, tracks: &[Track]) {
        if let Ok(mut files) = self.files.lock() {
            for t in tracks {
                let entry = match &t.remote_url {
                    Some(url) => MediaEntry::Remote {
                        url: url.clone(),
                        ext: t.ext.clone(),
                    },
                    None => MediaEntry::Local {
                        path: t.path.clone(),
                        ext: t.ext.clone(),
                    },
                };
                files.insert(t.id, entry);
            }
        }
    }

    pub fn url_for(&self, track: &Track) -> String {
        format!(
            "http://{}:{}/media/{}.{}",
            self.current_ip(),
            self.port,
            track.id,
            track.ext
        )
    }

    /// Live desktop-audio buffer served at `/stream.wav`.
    pub fn stream(&self) -> Arc<AudioStream> {
        Arc::clone(&self.stream)
    }

    /// Live stream URL on the selected network card.
    pub fn stream_url(&self) -> String {
        format!("http://{}:{}/stream.wav", self.current_ip(), self.stream_port)
    }
}

impl Drop for MediaServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// tiny_http closes its listening socket on an internal accept thread after `Server::drop`.
/// Give that thread a brief bounded opportunity to finish before reporting shutdown complete.
fn wait_for_port_closed(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(1);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    loop {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(50)) {
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => {}
            Err(_) => return,
        }
        if Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn handle(request: tiny_http::Request, files: &Mutex<HashMap<u64, MediaEntry>>) {
    let head = request.method() == &Method::Head;
    if request.method() != &Method::Get && !head {
        let _ = request.respond(Response::empty(StatusCode(405)));
        return;
    }
    let path = request.url().split('?').next().unwrap_or("");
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
    let Some(entry) = entry else {
        let _ = request.respond(Response::empty(StatusCode(404)));
        return;
    };
    let range = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.as_str().trim().to_string());
    match entry {
        MediaEntry::Local { path: file_path, ext } => {
            serve_local(request, &file_path, content_type(&ext), head, range)
        }
        MediaEntry::Remote { url, ext } => {
            serve_remote(request, &url, &ext, head, range)
        }
    }
}

fn serve_local(
    request: tiny_http::Request,
    file_path: &PathBuf,
    mime: &str,
    head: bool,
    range: Option<String>,
) {
    let Ok(meta) = std::fs::metadata(file_path) else {
        let _ = request.respond(Response::empty(StatusCode(404)));
        return;
    };
    let total = meta.len();
    if total == 0 {
        let _ = request.respond(Response::empty(StatusCode(404)));
        return;
    }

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
    push(b"Content-Type", mime.to_string());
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
        )
        .with_chunked_threshold(usize::MAX);
        let _ = request.respond(response);
        return;
    }

    let Ok(mut file) = File::open(file_path) else {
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
    )
    .with_chunked_threshold(usize::MAX);
    let _ = request.respond(response);
}

fn remote_agent() -> ureq_tls::Agent {
    static AGENT: OnceLock<ureq_tls::Agent> = OnceLock::new();
    AGENT
        .get_or_init(|| crate::http::agent(None, Some(Duration::from_secs(30))))
        .clone()
}

fn response_header<B>(response: &ureq_tls::http::Response<B>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string())
}

struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Buffers a response whose origin did not provide a length. The file is closed before it is
/// returned, so `serve_local` can reopen it and `TempPath` can remove it afterwards.
fn spool_remote<R: Read>(mut reader: R) -> Result<TempPath, String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "rustonos-remote-{}-{nanos}-{count}.tmp",
        std::process::id()
    ));
    let result = (|| -> Result<(), String> {
        let mut file = File::create(&path)
            .map_err(|err| format!("could not create temporary media file: {err}"))?;
        std::io::copy(&mut reader, &mut file)
            .map_err(|err| format!("could not buffer remote media: {err}"))?;
        file.flush()
            .map_err(|err| format!("could not flush temporary media file: {err}"))?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = std::fs::remove_file(&path);
        return Err(err);
    }
    Ok(TempPath(path))
}

/// Streams a Navidrome track through this PC, forwarding Range requests so Sonos can seek.
fn serve_remote(
    request: tiny_http::Request,
    url: &str,
    ext: &str,
    head: bool,
    range: Option<String>,
) {
    let agent = remote_agent();
    let mut call = if head { agent.head(url) } else { agent.get(url) };
    if let Some(range) = range.as_deref() {
        call = call.header("Range", range);
    }
    let response = match call.call() {
        Ok(response) => response,
        Err(_) => {
            logging::push("Remote media stream could not connect");
            let _ = request.respond(Response::empty(StatusCode(502)));
            return;
        }
    };
    let status = response.status().as_u16();
    if status != 200 && status != 206 {
        logging::push(format!("Remote media returned HTTP {status}"));
        let _ = request.respond(Response::empty(StatusCode(status)));
        return;
    }

    let known_len = response_header(&response, "content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|len| *len > 0);
    let mime = response_header(&response, "content-type")
        .unwrap_or_else(|| content_type(ext).to_string());
    let Some(len) = known_len else {
        // Navidrome can use chunked transfer encoding for transcoded tracks. Fetch a complete
        // representation without Range when needed, then let the local file server provide
        // accurate lengths and ranges instead of forwarding an unusable streaming response.
        logging::push("Remote media omitted Content-Length; buffering track");
        let full_response = if head || range.is_some() {
            drop(response);
            match agent.get(url).call() {
                Ok(response) => response,
                Err(_) => {
                    logging::push("Remote media stream could not connect while buffering");
                    let _ = request.respond(Response::empty(StatusCode(502)));
                    return;
                }
            }
        } else {
            response
        };
        let full_status = full_response.status().as_u16();
        if full_status != 200 {
            logging::push(format!(
                "Remote media returned HTTP {full_status} while buffering"
            ));
            let _ = request.respond(Response::empty(StatusCode(full_status)));
            return;
        }
        let full_mime = response_header(&full_response, "content-type").unwrap_or(mime);
        let temp = match spool_remote(full_response.into_body().into_reader()) {
            Ok(temp) => temp,
            Err(err) => {
                logging::push(format!("Remote media could not be buffered: {err}"));
                let _ = request.respond(Response::empty(StatusCode(502)));
                return;
            }
        };
        serve_local(request, &temp.0, &full_mime, head, range);
        return;
    };

    let content_range = response_header(&response, "content-range");
    let mut headers = Vec::new();
    let mut push = |name: &[u8], value: String| {
        if let Ok(h) = Header::from_bytes(name, value) {
            headers.push(h);
        }
    };
    push(b"Content-Type", mime);
    push(b"Accept-Ranges", "bytes".into());
    if let Some(content_range) = content_range {
        push(b"Content-Range", content_range);
    }
    push(b"transferMode.dlna.org", "Streaming".into());
    push(
        b"contentFeatures.dlna.org",
        "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000".into(),
    );
    push(b"Cache-Control", "no-store".into());

    if head {
        let out = Response::new(
            StatusCode(status),
            headers,
            std::io::empty(),
            Some(len),
            None,
        )
        .with_chunked_threshold(usize::MAX);
        let _ = request.respond(out);
        return;
    }

    let reader = response.into_body().into_reader();
    let out = Response::new(StatusCode(status), headers, reader, Some(len), None)
        .with_chunked_threshold(usize::MAX);
    let _ = request.respond(out);
}

/// Minimal HTTP/1.0 server for the endless WAV stream. Sonos closes the connection to stop.
fn serve_stream(connection: TcpStream, audio: &Arc<AudioStream>) {
    // On Windows an accepted socket can inherit the listener's non-blocking mode. Without
    // this, write_all fails immediately with WSAEWOULDBLOCK as soon as the send buffer fills
    // instead of waiting for Sonos to consume the stream.
    let _ = connection.set_nonblocking(false);
    let _ = connection.set_nodelay(true);
    let _ = connection.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = connection.set_write_timeout(Some(Duration::from_secs(15)));
    // A small kernel send buffer makes TCP backpressure reflect Sonos's real consumption
    // rate quickly, so the client's adaptive resampler can bound latency and absorb drift.
    let _ = socket2::SockRef::from(&connection)
        .set_send_buffer_size(STREAM_SEND_BUFFER_BYTES);
    let peer = connection
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "?".into());
    let Ok(read_side) = connection.try_clone() else {
        logging::push(format!("Stream: could not read request from {peer}"));
        return;
    };
    let mut reader = BufReader::new(read_side);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let request_line = request_line.trim();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    let path = raw_path.split('?').next().unwrap_or("");

    let mut has_range = false;
    let mut range = String::new();
    let mut user_agent = String::new();
    let mut total_headers = 0usize;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => {
                total_headers += n;
                if total_headers > 16 * 1024 {
                    logging::push(format!("Stream: oversized headers from {peer}"));
                    return;
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    let name = name.trim();
                    let value = value.trim();
                    if name.eq_ignore_ascii_case("range") {
                        has_range = true;
                        range = value.to_string();
                    } else if name.eq_ignore_ascii_case("user-agent") {
                        user_agent = value.to_string();
                    }
                }
            }
            Err(_) => return,
        }
    }
    logging::push(format!(
        "Stream request from {peer}: {method} {raw_path} {version}{}{}{}",
        if range.is_empty() {
            String::new()
        } else {
            format!(" [Range: {range}]")
        },
        if user_agent.is_empty() {
            String::new()
        } else {
            format!(" [UA: {user_agent}]")
        },
        if audio.is_active() { "" } else { " (stream inactive)" },
    ));

    let head = method.eq_ignore_ascii_case("HEAD");
    if !method.eq_ignore_ascii_case("GET") && !head {
        let _ = write_response(
            &connection,
            "HTTP/1.0 405 Method Not Allowed\r\nConnection: close\r\n\r\n",
        );
        return;
    }
    if path != "/stream.wav" || !audio.is_active() {
        let _ = write_response(
            &connection,
            "HTTP/1.0 404 Not Found\r\nConnection: close\r\n\r\n",
        );
        return;
    }
    if has_range {
        // Sonos probes WAV streams with Range headers as if they were seekable files.
        logging::push(format!("Stream {peer}: rejected Range probe with 416"));
        let _ = write_response(
            &connection,
            "HTTP/1.0 416 Range Not Satisfiable\r\nConnection: close\r\nAccept-Ranges: none\r\nContent-Range: bytes */*\r\n\r\n",
        );
        return;
    }

    let Some(mut source) = audio.subscribe() else {
        let _ = write_response(
            &connection,
            "HTTP/1.0 404 Not Found\r\nConnection: close\r\n\r\n",
        );
        return;
    };
    let headers = "HTTP/1.0 200 OK\r\n\
Content-Type: audio/wav\r\n\
Connection: close\r\n\
Cache-Control: no-cache, no-store\r\n\
Accept-Ranges: none\r\n\
transferMode.dlna.org: Streaming\r\n\
contentFeatures.dlna.org: DLNA.ORG_PN=WAV;DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000\r\n\r\n";
    if write_response(&connection, headers).is_err() {
        logging::push(format!("Stream {peer}: failed to send headers"));
        return;
    }
    if head {
        logging::push(format!("Stream {peer}: sent HEAD audio/wav"));
        return;
    }
    logging::push(format!("Stream {peer}: connected, sending audio/wav"));
    let mut writer = &connection;
    let mut buf = [0u8; 4096];
    let mut sent = 0u64;
    let mut write_error = None;
    loop {
        match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Err(err) = writer.write_all(&buf[..n]) {
                    write_error = Some(err);
                    break;
                }
                sent += n as u64;
            }
            Err(_) => break,
        }
    }
    logging::push(match write_error {
        Some(err) => format!("Stream {peer}: ended after {sent} bytes (write failed: {err})"),
        None => format!("Stream {peer}: ended after {sent} bytes"),
    });
}

fn write_response(connection: &TcpStream, text: &str) -> std::io::Result<()> {
    let mut writer = connection;
    writer.write_all(text.as_bytes())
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
    use std::net::TcpStream;

    fn request(port: u16, raw: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn shutdown_releases_media_and_stream_listeners() {
        let mut server = MediaServer::start().unwrap();
        let media_port = server.port;
        let stream_port = server.stream_port;

        server.shutdown();

        assert!(
            TcpStream::connect(("127.0.0.1", media_port)).is_err(),
            "media port {media_port} is still accepting connections"
        );
        assert!(
            TcpStream::connect(("127.0.0.1", stream_port)).is_err(),
            "stream port {stream_port} is still accepting connections"
        );
    }

    #[test]
    fn shutdown_ends_an_active_live_stream() {
        let mut server = MediaServer::start().unwrap();
        let stream = server.stream();
        let generation = stream.begin();
        stream.push(generation, &[0u8; 64]);

        let mut client = TcpStream::connect(("127.0.0.1", server.stream_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(
                b"GET /stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let done = line == "\r\n" || line == "\n";
            headers.push_str(&line);
            if done {
                break;
            }
        }
        assert!(headers.starts_with("HTTP/1.0 200"), "{headers}");

        server.shutdown();

        let mut body = Vec::new();
        reader.read_to_end(&mut body).unwrap();
    }

    #[test]
    fn selected_network_card_ip_is_used_in_urls() {
        let server = MediaServer::start().unwrap();
        let selected: IpAddr = "192.168.68.66".parse().unwrap();
        server.set_ip(selected);
        let track = Track {
            id: 4242,
            path: "x.mp3".into(),
            title: "Test".into(),
            artist: "Test".into(),
            album: "Test".into(),
            secs: 1,
            ext: "mp3".into(),
            cover_id: None,
            remote_url: None,
            added_at: 0,
        };
        assert_eq!(
            server.url_for(&track),
            format!("http://192.168.68.66:{}/media/4242.mp3", server.port)
        );
        assert_eq!(
            server.stream_url(),
            format!("http://192.168.68.66:{}/stream.wav", server.stream_port)
        );
    }

    #[test]
    fn serves_full_and_ranged_audio_with_dlna_headers() {
        let server = MediaServer::start().unwrap();
        let path = std::env::temp_dir().join(format!("rustonos-test-{}.mp3", std::process::id()));
        let bytes: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let track = Track {
            id: 4242,
            path: path.clone(),
            title: "Test".into(),
            artist: "Test".into(),
            album: "Test".into(),
            secs: 1,
            ext: "mp3".into(),
            cover_id: None,
            remote_url: None,
            added_at: 0,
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
        assert!(lower.contains("content-length: 100000"), "{head}");
        assert!(!lower.contains("transfer-encoding: chunked"), "{head}");
        assert!(lower.contains("dlna.org_op=01"), "{head}");
        assert_eq!(
            lower.matches("content-length:").count(),
            1,
            "one length header: {head}"
        );

        let full = request(
            server.port,
            "GET /media/4242.mp3 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        let full_lower = full.to_ascii_lowercase();
        assert!(full.starts_with("HTTP/1.1 200"), "{full}");
        assert!(
            full_lower.contains("content-length: 100000\r\n"),
            "{full}"
        );
        assert!(
            !full_lower.contains("transfer-encoding: chunked"),
            "{full}"
        );

        let part = request(
            server.port,
            "GET /media/4242.mp3 HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=10-19\r\nConnection: close\r\n\r\n",
        );
        assert!(part.starts_with("HTTP/1.1 206"), "{part}");
        let lower = part.to_ascii_lowercase();
        assert!(lower.contains("content-range: bytes 10-19/100000"), "{part}");
        assert!(lower.contains("content-length: 10\r\n"), "{part}");
        assert!(!lower.contains("transfer-encoding: chunked"), "{part}");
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
    fn proxies_remote_track_and_forwards_range() {
        let origin = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let origin_port = origin
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .unwrap();
        let bytes: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let origin_bytes = bytes.clone();
        let origin_thread = std::thread::spawn(move || {
            for request in origin.incoming_requests().take(1) {
                let ranged = request.headers().iter().any(|header| {
                    header.field.equiv("Range") && header.value.as_str().contains("10-19")
                });
                let response = if ranged {
                    let response = tiny_http::Response::from_data(origin_bytes[10..20].to_vec())
                        .with_status_code(206);
                    response
                } else {
                    tiny_http::Response::from_data(origin_bytes.clone())
                };
                let mut response = response;
                if ranged {
                    response.add_header(
                        Header::from_bytes(&b"Content-Range"[..], "bytes 10-19/100000").unwrap(),
                    );
                }
                request.respond(response).unwrap();
            }
        });

        let server = MediaServer::start().unwrap();
        let track = Track {
            id: 5252,
            path: "navidrome:5252".into(),
            title: "Remote".into(),
            artist: "Test".into(),
            album: "Test".into(),
            secs: 1,
            ext: "mp3".into(),
            cover_id: None,
            remote_url: Some(format!(
                "http://127.0.0.1:{origin_port}/stream?id=5252"
            )),
            added_at: 0,
        };
        server.register(std::slice::from_ref(&track));

        let part = request(
            server.port,
            "GET /media/5252.mp3 HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=10-19\r\nConnection: close\r\n\r\n",
        );
        origin_thread.join().unwrap();
        assert!(part.starts_with("HTTP/1.1 206"), "{part}");
        let lower = part.to_ascii_lowercase();
        assert!(lower.contains("content-range: bytes 10-19/100000"), "{part}");
        assert!(lower.contains("content-length: 10\r\n"), "{part}");
        assert!(!lower.contains("transfer-encoding: chunked"), "{part}");
        let body = &part.as_bytes()[part.as_bytes().len() - 10..];
        assert_eq!(body, &bytes[10..20]);
    }

    #[test]
    fn proxies_remote_head_using_head() {
        let origin = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let origin_port = origin
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .unwrap();
        let origin_thread = std::thread::spawn(move || {
            let request = origin.incoming_requests().next().unwrap();
            let is_head = request.method() == &Method::Head;
            request
                .respond(tiny_http::Response::from_data(vec![0u8; 32]))
                .unwrap();
            is_head
        });

        let server = MediaServer::start().unwrap();
        let track = Track {
            id: 5353,
            path: "navidrome:5353".into(),
            title: "Remote".into(),
            artist: "Test".into(),
            album: "Test".into(),
            secs: 1,
            ext: "mp3".into(),
            cover_id: None,
            remote_url: Some(format!(
                "http://127.0.0.1:{origin_port}/stream?id=5353"
            )),
            added_at: 0,
        };
        server.register(std::slice::from_ref(&track));

        let head = request(
            server.port,
            "HEAD /media/5353.mp3 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        assert!(origin_thread.join().unwrap(), "proxy must forward HEAD");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(
            head.to_ascii_lowercase().contains("content-length: 32"),
            "{head}"
        );
    }

    #[test]
    fn buffers_chunked_remote_track_with_known_length() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_port = listener.local_addr().unwrap().port();
        let origin_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                let read = reader.read_line(&mut line).unwrap();
                if read == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
                )
                .unwrap();
        });

        let server = MediaServer::start().unwrap();
        let track = Track {
            id: 5454,
            path: "navidrome:5454".into(),
            title: "Remote".into(),
            artist: "Test".into(),
            album: "Test".into(),
            secs: 1,
            ext: "mp3".into(),
            cover_id: None,
            remote_url: Some(format!(
                "http://127.0.0.1:{origin_port}/stream?id=5454"
            )),
            added_at: 0,
        };
        server.register(std::slice::from_ref(&track));

        let response = request(
            server.port,
            "GET /media/5454.mp3 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        origin_thread.join().unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let lower = response.to_ascii_lowercase();
        assert!(lower.contains("content-length: 11\r\n"), "{response}");
        assert!(!lower.contains("transfer-encoding: chunked"), "{response}");
        assert!(response.ends_with("hello world"), "{response}");
    }

    #[test]
    fn buffers_chunked_remote_head_then_get() {
        let origin = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let origin_port = origin
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .unwrap();
        let origin_thread = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for request in origin.incoming_requests().take(2) {
                requests.push((
                    request.method() == &Method::Head,
                    request.headers().iter().any(|header| {
                        header.field.equiv("Range")
                    }),
                ));
                let response = tiny_http::Response::new(
                    StatusCode(200),
                    vec![Header::from_bytes(
                        &b"Content-Type"[..],
                        &b"audio/mpeg"[..],
                    )
                    .unwrap()],
                    std::io::Cursor::new(b"hello world".to_vec()),
                    None,
                    None,
                );
                request.respond(response).unwrap();
            }
            requests
        });

        let server = MediaServer::start().unwrap();
        let track = Track {
            id: 5455,
            path: "navidrome:5455".into(),
            title: "Remote".into(),
            artist: "Test".into(),
            album: "Test".into(),
            secs: 1,
            ext: "mp3".into(),
            cover_id: None,
            remote_url: Some(format!(
                "http://127.0.0.1:{origin_port}/stream?id=5455"
            )),
            added_at: 0,
        };
        server.register(std::slice::from_ref(&track));

        let head = request(
            server.port,
            "HEAD /media/5455.mp3 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(
            origin_thread.join().unwrap(),
            vec![(true, false), (false, false)]
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(
            head.to_ascii_lowercase().contains("content-length: 11\r\n"),
            "{head}"
        );
        assert!(!head.ends_with("hello world"), "{head}");
    }

    #[test]
    fn live_stream_survives_a_full_send_buffer() {
        let mut server = MediaServer::start().unwrap();
        let stream = server.stream();
        let generation = stream.begin();

        let mut client = TcpStream::connect(("127.0.0.1", server.stream_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        client
            .write_all(b"GET /stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut reader = BufReader::new(client);
        let mut line = String::new();
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line == "\n" {
                break;
            }
        }
        let frames: Vec<u8> = (0..10_000i32)
            .flat_map(|i| {
                let sample = (i as i16).to_le_bytes();
                [sample[0], sample[1], sample[0], sample[1]]
            })
            .collect();
        stream.push(generation, &frames);
        let mut body = vec![0u8; 44 + 30_000];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(&body[..4], b"RIFF");
        stream.end(generation);
        server.shutdown();
    }

    #[test]
    fn serves_live_desktop_audio_stream() {
        let server = MediaServer::start().unwrap();
        let stream = server.stream();

        let missing = request(
            server.stream_port,
            "GET /stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        assert!(missing.starts_with("HTTP/1.0 404"), "{missing}");

        let generation = stream.begin();
        stream.push(generation, &[0u8; 64]);

        let ranged = request(
            server.stream_port,
            "GET /stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-\r\nConnection: close\r\n\r\n",
        );
        assert!(ranged.starts_with("HTTP/1.0 416"), "{ranged}");

        let closer = {
            let stream = Arc::clone(&stream);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(80));
                stream.end(generation);
            })
        };
        let response = request(
            server.stream_port,
            "GET /stream.wav HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        );
        closer.join().unwrap();
        assert!(response.starts_with("HTTP/1.0 200"));
        let lower = response.to_ascii_lowercase();
        assert!(lower.contains("content-type: audio/wav"), "{lower}");
        assert!(lower.contains("connection: close"), "{lower}");
        assert!(lower.contains("accept-ranges: none"), "{lower}");
        assert!(lower.contains("dlna.org_pn=wav"), "{lower}");
        assert!(lower.contains("dlna.org_op=00"), "{lower}");
        assert!(!lower.contains("transfer-encoding: chunked"), "{lower}");
        assert!(response.contains("RIFF") && response.contains("WAVE"));
    }
}
