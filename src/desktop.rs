//! Streams this PC's system audio to Sonos.
//!
//! On Windows, the capture thread records the default playback device in loopback mode
//! (WASAPI shared mode), converts the device mix format to 48 kHz stereo 16-bit PCM and
//! pushes it into a small live buffer. Each HTTP client gets its own queue (Sonos often
//! opens more than one connection), and the stream server writes the buffer out as an
//! endless WAV file over plain HTTP/1.0 — no chunked encoding, which Sonos rejects.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const BITS: u16 = 16;
pub const BYTES_PER_FRAME: usize = (CHANNELS as usize) * (BITS as usize / 8);

/// Keep the kernel socket buffer small so TCP backpressure reflects the speaker's actual
/// consumption rate promptly instead of hiding hundreds of milliseconds of drift/latency.
pub const STREAM_SEND_BUFFER_BYTES: usize = 4 * 1024;

/// Backlog held in each client's own queue. It stays below the socket send buffer so a new
/// connection starts with live audio only: Sonos drops connections that are handed a large
/// pre-filled burst immediately after the WAV header.
const TARGET_BUFFER_MS: usize = 20;
const TARGET_BUFFER_FRAMES: usize = SAMPLE_RATE as usize * TARGET_BUFFER_MS / 1000;
/// Hard cap if the speaker stalls completely; the controller normally keeps the queue near
/// TARGET_BUFFER_FRAMES and the oldest audio is dropped only as a last-resort latency bound.
const MAX_BUFFER_MS: usize = 400;
const MAX_BUFFER_FRAMES: usize = SAMPLE_RATE as usize * MAX_BUFFER_MS / 1000;

/// Adaptive output/input frame ratio. Real sound-card and Sonos clocks differ by a few tens
/// to a few hundred ppm; resampling slightly +/-1.5 % keeps the queue at its target forever.
const MIN_RATE: f64 = 0.985;
const MAX_RATE: f64 = 1.015;
/// Integral authority is far above real crystal drift (typically < 0.02 %) but bounded so a
/// temporary capture/network gap cannot wind the pitch far off before recovering.
const MAX_INTEGRAL: f64 = 0.003;
const RATE_KP: f64 = 0.006;
const RATE_KI: f64 = 0.001;
const FILL_FILTER_SECS: f64 = 0.5;
const CONTROL_MIN_INTERVAL: Duration = Duration::from_millis(10);

type Frame = [i16; 2];

struct ClientState {
    id: u64,
    buf: VecDeque<Frame>,
    resampler: Resampler,
}

struct StreamState {
    active: bool,
    generation: u64,
    error: Option<String>,
    clients: Vec<ClientState>,
    next_client: u64,
}

/// Thread-safe live PCM buffer shared between the capture thread and HTTP stream readers.
pub struct AudioStream {
    state: Mutex<StreamState>,
    cv: Condvar,
}

impl AudioStream {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(StreamState {
                active: false,
                generation: 0,
                error: None,
                clients: Vec::new(),
                next_client: 0,
            }),
            cv: Condvar::new(),
        }
    }

    /// Resets the buffer and marks a new capture session as live.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn begin(&self) -> u64 {
        let mut st = self.lock();
        st.generation = st.generation.wrapping_add(1);
        st.clients.clear();
        st.active = true;
        st.error = None;
        self.cv.notify_all();
        st.generation
    }

    /// Pushes 48 kHz stereo 16-bit little-endian PCM. `bytes` must contain complete 4-byte
    /// frames; any trailing partial frame is ignored.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn push(&self, generation: u64, bytes: &[u8]) -> bool {
        let frames: Vec<Frame> = bytes.chunks_exact(BYTES_PER_FRAME).map(decode_frame).collect();
        let mut st = self.lock();
        if !st.active || st.generation != generation {
            return false;
        }
        if !frames.is_empty() {
            for client in &mut st.clients {
                let dropped = append_capped(&mut client.buf, &frames, MAX_BUFFER_FRAMES);
                if dropped > 0 {
                    client.resampler.discard_front(dropped);
                }
            }
            self.cv.notify_all();
        }
        true
    }

    /// Normal end of a capture session: connected readers reach EOF immediately.
    pub fn end(&self, generation: u64) {
        let mut st = self.lock();
        if st.generation == generation {
            st.active = false;
            st.clients.clear();
            self.cv.notify_all();
        }
    }

    /// Closes the stream for good, including readers that outlive a capture session.
    pub fn close(&self) {
        let mut st = self.lock();
        st.active = false;
        st.clients.clear();
        self.cv.notify_all();
    }

    /// Unexpected capture failure; remembers the reason so the UI can report it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn fail(&self, generation: u64, message: String) {
        let mut st = self.lock();
        if st.generation == generation {
            st.active = false;
            st.clients.clear();
            st.error = Some(message);
            self.cv.notify_all();
        }
    }

    pub fn is_active(&self) -> bool {
        self.lock().active
    }

    pub fn error(&self) -> Option<String> {
        self.lock().error.clone()
    }

    /// Adds a listener with an empty queue: it starts at the current live point and waits for
    /// a small fresh pre-buffer instead of receiving old audio in one burst.
    pub fn subscribe(self: &Arc<Self>) -> Option<StreamReader> {
        let mut st = self.lock();
        if !st.active {
            return None;
        }
        let id = st.next_client;
        st.next_client = st.next_client.wrapping_add(1);
        st.clients.push(ClientState {
            id,
            buf: VecDeque::with_capacity(MAX_BUFFER_FRAMES),
            resampler: Resampler::new(),
        });
        Some(StreamReader {
            stream: Arc::clone(self),
            generation: st.generation,
            id,
            header: wav_header(),
            header_pos: 0,
            clock: ClockSync::new(),
            started: false,
            pending: [0; BYTES_PER_FRAME],
            pending_pos: 0,
            pending_len: 0,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StreamState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Default for AudioStream {
    fn default() -> Self {
        Self::new()
    }
}

fn decode_frame(chunk: &[u8]) -> Frame {
    [
        i16::from_le_bytes([chunk[0], chunk[1]]),
        i16::from_le_bytes([chunk[2], chunk[3]]),
    ]
}

/// Appends frames to a bounded queue and returns how many oldest frames were dropped.
fn append_capped(buf: &mut VecDeque<Frame>, frames: &[Frame], cap: usize) -> usize {
    let old_len = buf.len();
    if frames.len() >= cap {
        buf.clear();
        buf.extend(frames[frames.len() - cap..].iter().copied());
        return old_len + frames.len() - cap;
    }
    buf.extend(frames.iter().copied());
    let excess = buf.len().saturating_sub(cap);
    if excess > 0 {
        buf.drain(..excess);
    }
    excess
}

/// Streaming linear resampler that consumes whole frames from the client queue.
/// `position` is the fractional index of the next output frame relative to the queue front.
struct Resampler {
    position: f64,
}

impl Resampler {
    fn new() -> Self {
        Self { position: 0.0 }
    }

    /// Called when the queue cap drops frames from its front. Keeps the read position aligned.
    fn discard_front(&mut self, frames: usize) {
        if frames == 0 {
            return;
        }
        let shift = frames as f64;
        if self.position <= shift {
            self.position = 0.0;
        } else {
            self.position -= shift;
        }
    }

    /// Generates up to `max_frames` output frames, consuming input frames as needed.
    /// `step` is input frames per output frame (1 / playback rate ratio).
    fn produce(
        &mut self,
        buf: &mut VecDeque<Frame>,
        out: &mut [u8],
        max_frames: usize,
        step: f64,
    ) -> usize {
        let max_frames = max_frames.min(out.len() / BYTES_PER_FRAME);
        let mut produced = 0;
        while produced < max_frames {
            let whole = self.position.floor() as usize;
            let frac = self.position - whole as f64;
            let extra = if frac > 0.0 { 2 } else { 1 };
            if buf.len() < whole + extra {
                break;
            }
            if whole > 0 {
                buf.drain(..whole);
                self.position -= whole as f64;
            }
            let current = buf[0];
            let frame = if frac <= 0.0 {
                current
            } else {
                let next = buf[1];
                let f = frac as f32;
                let left = current[0] as f32 + (next[0] as f32 - current[0] as f32) * f;
                let right = current[1] as f32 + (next[1] as f32 - current[1] as f32) * f;
                [round_sample(left), round_sample(right)]
            };
            let offset = produced * BYTES_PER_FRAME;
            out[offset..offset + 2].copy_from_slice(&frame[0].to_le_bytes());
            out[offset + 2..offset + 4].copy_from_slice(&frame[1].to_le_bytes());
            produced += 1;
            self.position += step;
        }
        produced
    }
}

fn round_sample(value: f32) -> i16 {
    value.round().clamp(-32_768.0, 32_767.0) as i16
}

/// Per-listener clock-drift controller. `ratio` is output frames per input frame:
/// a ratio below 1 consumes input faster (drains a growing queue), above 1 stretches it.
struct ClockSync {
    ratio: f64,
    integral: f64,
    filtered_fill: f64,
    last_update: Option<Instant>,
}

impl ClockSync {
    fn new() -> Self {
        Self {
            ratio: 1.0,
            integral: 0.0,
            filtered_fill: TARGET_BUFFER_FRAMES as f64,
            last_update: None,
        }
    }

    fn step(&self) -> f64 {
        1.0 / self.ratio
    }

    fn update(&mut self, fill_frames: usize, now: Instant) {
        let dt = match self.last_update {
            None => {
                self.last_update = Some(now);
                self.filtered_fill = fill_frames as f64;
                return;
            }
            Some(previous) => now.saturating_duration_since(previous).as_secs_f64(),
        };
        if dt < CONTROL_MIN_INTERVAL.as_secs_f64() {
            return;
        }
        self.last_update = Some(now);
        self.adjust(fill_frames, dt.min(0.25));
    }

    fn adjust(&mut self, fill_frames: usize, dt: f64) {
        let alpha = (dt / FILL_FILTER_SECS).clamp(0.0, 1.0);
        self.filtered_fill += alpha * (fill_frames as f64 - self.filtered_fill);
        let target = TARGET_BUFFER_FRAMES as f64;
        let error = (self.filtered_fill - target) / target;
        // Only integrate near the target: a startup/stall error must not wind up the pitch.
        if error.abs() < 0.35 {
            self.integral =
                (self.integral - RATE_KI * error * dt).clamp(-MAX_INTEGRAL, MAX_INTEGRAL);
        }
        // Too much buffered audio means the PC produces faster than the speaker consumes:
        // lower the output/input ratio to consume input faster. Too little -> raise it.
        self.ratio = (1.0 + self.integral - RATE_KP * error).clamp(MIN_RATE, MAX_RATE);
    }
}

/// Reader for `/stream.wav`: WAV header followed by live PCM. Silence is generated by the
/// capture thread; the reader only waits for real data or end of stream and adapts its
/// resampling ratio to the listener's consumption clock.
pub struct StreamReader {
    stream: Arc<AudioStream>,
    generation: u64,
    id: u64,
    header: [u8; 44],
    header_pos: usize,
    clock: ClockSync,
    started: bool,
    pending: [u8; BYTES_PER_FRAME],
    pending_pos: usize,
    pending_len: usize,
}

impl Read for StreamReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pending_pos < self.pending_len {
            let n = (self.pending_len - self.pending_pos).min(out.len());
            out[..n].copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + n]);
            self.pending_pos += n;
            if self.pending_pos == self.pending_len {
                self.pending_pos = 0;
                self.pending_len = 0;
            }
            return Ok(n);
        }
        if self.header_pos < self.header.len() {
            let n = (self.header.len() - self.header_pos).min(out.len());
            out[..n].copy_from_slice(&self.header[self.header_pos..self.header_pos + n]);
            self.header_pos += n;
            return Ok(n);
        }

        let into_pending = out.len() < BYTES_PER_FRAME;
        let max_frames = (out.len() / BYTES_PER_FRAME).max(1);
        let mut st = self.stream.lock();
        loop {
            if !st.active || st.generation != self.generation {
                return Ok(0);
            }
            let fill = {
                let Some(client) = st.clients.iter().find(|c| c.id == self.id) else {
                    return Ok(0);
                };
                client.buf.len()
            };
            if !self.started {
                if fill < TARGET_BUFFER_FRAMES {
                    let (guard, _) = self
                        .stream
                        .cv
                        .wait_timeout(st, Duration::from_millis(25))
                        .unwrap_or_else(|e| e.into_inner());
                    st = guard;
                    continue;
                }
                self.started = true;
            }
            self.clock.update(fill, Instant::now());
            let step = self.clock.step();
            let produced = {
                let Some(client) = st.clients.iter_mut().find(|c| c.id == self.id) else {
                    return Ok(0);
                };
                if into_pending {
                    let mut scratch = [0u8; BYTES_PER_FRAME];
                    let n = client
                        .resampler
                        .produce(&mut client.buf, &mut scratch, 1, step);
                    if n == 1 {
                        self.pending = scratch;
                        self.pending_len = BYTES_PER_FRAME;
                    }
                    n
                } else {
                    client
                        .resampler
                        .produce(&mut client.buf, out, max_frames, step)
                }
            };
            if produced > 0 {
                if into_pending {
                    let n = out.len();
                    out.copy_from_slice(&self.pending[..n]);
                    self.pending_pos = n;
                    return Ok(n);
                }
                return Ok(produced * BYTES_PER_FRAME);
            }
            let (guard, _) = self
                .stream
                .cv
                .wait_timeout(st, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        let mut st = self.stream.lock();
        if let Some(pos) = st.clients.iter().position(|c| c.id == self.id) {
            st.clients.remove(pos);
        }
    }
}

/// Canonical 44-byte WAV header for an endless 48 kHz / stereo / 16-bit PCM stream.
pub fn wav_header() -> [u8; 44] {
    let byte_rate = SAMPLE_RATE * (CHANNELS as u32) * (BITS as u32 / 8);
    let block_align = CHANNELS * (BITS / 8);
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&CHANNELS.to_le_bytes());
    h[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    h[32..34].copy_from_slice(&block_align.to_le_bytes());
    h[34..36].copy_from_slice(&BITS.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
    h
}

// ---------------------------------------------------------------------------
// Mix-format conversion to 48 kHz stereo 16-bit PCM
// ---------------------------------------------------------------------------

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleKind {
    Float32,
    Int,
}

/// Converts the Windows endpoint mix format into the stream's fixed PCM format.
#[cfg(any(windows, test))]
struct PcmConverter {
    kind: SampleKind,
    sample_bytes: usize,
    block_align: usize,
    channels: usize,
    step: f64,
    next_time: f64,
    received: u64,
    prev: Option<[f32; 2]>,
}

#[cfg(any(windows, test))]
impl PcmConverter {
    fn new(
        kind: SampleKind,
        bits: u16,
        channels: u16,
        sample_rate: u32,
        block_align: u16,
    ) -> Result<Self, String> {
        let sample_bytes = match (kind, bits) {
            (SampleKind::Float32, 32) => 4,
            (SampleKind::Int, 16) => 2,
            (SampleKind::Int, 24) => 3,
            (SampleKind::Int, 32) => 4,
            _ => {
                return Err(format!(
                    "Unsupported audio format ({kind:?}, {bits} bits)"
                ));
            }
        };
        if channels == 0 || sample_rate == 0 {
            return Err("The playback device reported an invalid audio format.".into());
        }
        let expected_align = sample_bytes * channels as usize;
        if block_align as usize != expected_align {
            return Err("The playback device reported an unexpected frame layout.".into());
        }
        Ok(Self {
            kind,
            sample_bytes,
            block_align: block_align as usize,
            channels: channels as usize,
            step: f64::from(sample_rate) / f64::from(SAMPLE_RATE),
            next_time: 0.0,
            received: 0,
            prev: None,
        })
    }

    fn convert(&mut self, bytes: &[u8]) -> Vec<u8> {
        let frame_count = bytes.len() / self.block_align;
        if frame_count == 0 {
            return Vec::new();
        }

        let mut frames = Vec::with_capacity(frame_count);
        for i in 0..frame_count {
            let base = i * self.block_align;
            let left = self.read_sample(bytes, base);
            let right = if self.channels >= 2 {
                self.read_sample(bytes, base + self.sample_bytes)
            } else {
                left
            };
            frames.push([left, right]);
        }

        let packet_start = self.received as i64;
        self.received += frame_count as u64;
        let prev = self.prev;
        let first_available = if prev.is_some() {
            packet_start - 1
        } else {
            packet_start
        };
        let last_available = packet_start + frame_count as i64 - 1;
        let get = |idx: i64| -> [f32; 2] {
            if idx < packet_start {
                prev.unwrap_or([0.0, 0.0])
            } else {
                frames[(idx - packet_start) as usize]
            }
        };

        let mut out = Vec::with_capacity(
            ((frame_count as f64 / self.step).ceil() as usize + 2) * BYTES_PER_FRAME,
        );
        let mut t = self.next_time;
        loop {
            let i0 = t.floor() as i64;
            if i0 < first_available || i0 > last_available {
                break;
            }
            let frac = (t - i0 as f64) as f32;
            let frame = if frac == 0.0 {
                get(i0)
            } else {
                if i0 + 1 > last_available {
                    break;
                }
                let a = get(i0);
                let b = get(i0 + 1);
                [
                    a[0] + (b[0] - a[0]) * frac,
                    a[1] + (b[1] - a[1]) * frac,
                ]
            };
            push_stereo(&mut out, frame);
            t += self.step;
        }
        self.next_time = t;
        self.prev = Some(frames[frame_count - 1]);
        out
    }

    fn read_sample(&self, bytes: &[u8], offset: usize) -> f32 {
        let s = &bytes[offset..offset + self.sample_bytes];
        match (self.kind, self.sample_bytes) {
            (SampleKind::Float32, 4) => {
                let v = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                if v.is_finite() { v } else { 0.0 }
            }
            (SampleKind::Int, 2) => {
                f32::from(i16::from_le_bytes([s[0], s[1]])) / 32_768.0
            }
            (SampleKind::Int, 3) => {
                let raw = i32::from(s[0])
                    | (i32::from(s[1]) << 8)
                    | (i32::from(s[2]) << 16);
                let signed = (raw << 8) >> 8;
                signed as f32 / 8_388_608.0
            }
            (SampleKind::Int, 4) => {
                let raw = i32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                raw as f32 / 2_147_483_648.0
            }
            _ => 0.0,
        }
    }
}

#[cfg(any(windows, test))]
fn push_stereo(out: &mut Vec<u8>, frame: [f32; 2]) {
    for sample in frame {
        let v = (sample * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
}

/// Handle to a running desktop-audio capture thread.
pub struct Capture {
    stream: Arc<AudioStream>,
    generation: u64,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Capture {
    /// Starts loopback capture of the Windows default output device.
    pub fn start(stream: Arc<AudioStream>) -> Result<Self, String> {
        #[cfg(not(windows))]
        {
            let _ = stream;
            return Err("PC audio capture is only available on Windows.".into());
        }

        #[cfg(windows)]
        {
            use std::sync::mpsc;

            let generation = stream.begin();
            let stop = Arc::new(AtomicBool::new(false));
            let (ready_tx, ready_rx) = mpsc::channel();
            let thread_stream = Arc::clone(&stream);
            let thread_stop = Arc::clone(&stop);
            let join = match std::thread::Builder::new()
                .name("rustonos-pc-audio".into())
                .spawn(move || {
                    windows_capture::run(thread_stream, generation, thread_stop, ready_tx);
                }) {
                Ok(join) => join,
                Err(err) => {
                    stream.end(generation);
                    return Err(format!("Could not start PC audio capture: {err}"));
                }
            };
            match ready_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => Ok(Self {
                    stream,
                    generation,
                    stop,
                    join: Some(join),
                }),
                Ok(Err(err)) => {
                    stop.store(true, Ordering::Relaxed);
                    let _ = join.join();
                    stream.end(generation);
                    Err(err)
                }
                Err(_) => {
                    stop.store(true, Ordering::Relaxed);
                    let _ = join.join();
                    stream.end(generation);
                    Err("PC audio capture did not start in time.".into())
                }
            }
        }
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(join) = self.join.take() {
            self.stop.store(true, Ordering::Relaxed);
            let _ = join.join();
            self.stream.end(self.generation);
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Frames of silence for a quiet loopback period, capped per burst so a suspended/slept PC
/// cannot inject minutes of silence at once.
#[cfg(any(windows, test))]
fn silence_frame_count(elapsed: Duration) -> usize {
    let frames = (elapsed.as_secs_f64() * f64::from(SAMPLE_RATE)).round() as usize;
    frames.min(SAMPLE_RATE as usize / 5)
}

/// Replaces digital silence with very low-level dither (+/-1..4 LSB, around -84 dBFS).
/// Sonos eventually abandons an all-zero WAV stream; inaudible dither keeps the live stream
/// alive while the PC is quiet.
#[cfg(any(windows, test))]
fn fill_dither(pcm: &mut [u8], state: &mut u32) {
    for frame in pcm.chunks_exact_mut(BYTES_PER_FRAME) {
        for sample in frame.chunks_exact_mut(2) {
            *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let magnitude = 1 + ((*state >> 16) & 3) as i16;
            let value = if *state & 0x8000_0000 != 0 {
                -magnitude
            } else {
                magnitude
            };
            sample.copy_from_slice(&value.to_le_bytes());
        }
    }
}

#[cfg(windows)]
mod windows_capture {
    use super::{
        AudioStream, BYTES_PER_FRAME, PcmConverter, SampleKind, fill_dither, silence_frame_count,
    };
    use crate::logging;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use wasapi::{
        AudioCaptureClient, DeviceEnumerator, Direction, Handle, Role, SampleType, StreamMode,
        WasapiError, initialize_mta,
    };

    pub fn run(
        stream: Arc<AudioStream>,
        generation: u64,
        stop: Arc<AtomicBool>,
        ready: Sender<Result<(), String>>,
    ) {
        let result = capture(&stream, generation, &stop, &ready);
        if let Err(err) = result {
            logging::push(format!("PC audio capture error: {err}"));
            // If the start handshake is still waiting it gets the real reason; otherwise
            // the capture failed later and the stream records it for the UI.
            match ready.send(Err(err.clone())) {
                Ok(()) => stream.end(generation),
                Err(_) => stream.fail(generation, err),
            }
        }
    }

    fn capture(
        stream: &Arc<AudioStream>,
        generation: u64,
        stop: &Arc<AtomicBool>,
        ready: &Sender<Result<(), String>>,
    ) -> Result<(), String> {
        initialize_mta()
            .ok()
            .map_err(|e| format!("Windows audio is unavailable: {e:?}"))?;
        let enumerator =
            DeviceEnumerator::new().map_err(|e| format!("Windows audio is unavailable: {e}"))?;
        let device = enumerator
            .get_default_device_for_role(Direction::Render, Role::Multimedia)
            .or_else(|_| enumerator.get_default_device(Direction::Render))
            .map_err(|e| format!("No default playback device: {e}"))?;
        let mut client = device
            .get_iaudioclient()
            .map_err(|e| format!("Could not open the playback device: {e}"))?;

        let format = client
            .get_mixformat()
            .map_err(|e| format!("Could not read the playback format: {e}"))?;
        logging::push(format!(
            "WASAPI endpoint mix format: {format}"
        ));
        let (default_period, _) = client
            .get_device_period()
            .map_err(|e| format!("Could not read the audio period: {e}"))?;
        let mode = StreamMode::EventsShared {
            autoconvert: false,
            buffer_duration_hns: default_period.max(2_000_000),
        };
        client
            .initialize_client(&format, Direction::Capture, mode, None)
            .map_err(|e| format!("Could not open loopback capture: {e}"))?;

        let kind = match format.get_subformat() {
            Ok(SampleType::Float) => SampleKind::Float32,
            Ok(SampleType::Int) => SampleKind::Int,
            Err(e) => return Err(format!("Unsupported playback format: {e}")),
        };
        let mut converter = PcmConverter::new(
            kind,
            format.get_bitspersample(),
            format.get_nchannels(),
            format.get_samplespersec(),
            format.get_blockalign() as u16,
        )?;
        logging::push(format!(
            "WASAPI loopback ready: {kind:?}, {} bit, {} ch, {} Hz, block align {}",
            format.get_bitspersample(),
            format.get_nchannels(),
            format.get_samplespersec(),
            format.get_blockalign()
        ));

        let event = client
            .set_get_eventhandle()
            .map_err(|e| format!("Could not create the audio event: {e}"))?;
        let capture_client = client
            .get_audiocaptureclient()
            .map_err(|e| format!("Could not read the audio stream: {e}"))?;
        let block_align = format.get_blockalign() as usize;
        let frames = client
            .get_buffer_size()
            .map_err(|e| format!("Could not size the audio buffer: {e}"))?
            as usize;
        let mut buffer = vec![0u8; frames.max(1024) * block_align];

        client
            .start_stream()
            .map_err(|e| format!("Could not start loopback capture: {e}"))?;
        logging::push("WASAPI loopback capture started");
        ready
            .send(Ok(()))
            .map_err(|_| "PC audio capture was cancelled.".to_string())?;

        let result = capture_packets(
            stream,
            generation,
            stop,
            &event,
            &capture_client,
            &mut converter,
            &mut buffer,
            block_align,
        );
        let _ = client.stop_stream();
        result
    }

    fn capture_packets(
        stream: &Arc<AudioStream>,
        generation: u64,
        stop: &Arc<AtomicBool>,
        event: &Handle,
        capture_client: &AudioCaptureClient,
        converter: &mut PcmConverter,
        buffer: &mut Vec<u8>,
        block_align: usize,
    ) -> Result<(), String> {
        // WASAPI loopback produces no packets while the PC is silent. Generate the silence
        // here, on the capture timeline, instead of letting HTTP readers fabricate it on a
        // read timeout (which turned scheduler/network hiccups into dropouts and added lag).
        const SILENCE_TRIGGER: Duration = Duration::from_millis(20);
        const EVENT_WAIT_MS: u32 = 10;
        let mut got_packet = false;
        let mut got_audio = false;
        let mut total_bytes = 0u64;
        let mut last_packet = Instant::now();
        let mut silence = Vec::new();
        let mut dither_state = 0x9E37_79B9u32;
        while !stop.load(Ordering::Relaxed) {
            loop {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let next = capture_client
                    .get_next_packet_size()
                    .map_err(|e| format!("Loopback capture failed: {e}"))?;
                let Some(frames) = next else { break };
                if frames == 0 {
                    break;
                }
                let needed = frames as usize * block_align;
                if buffer.len() < needed {
                    buffer.resize(needed, 0);
                }
                let (read_frames, _) = capture_client
                    .read_from_device(&mut buffer[..needed])
                    .map_err(|e| format!("Loopback capture failed: {e}"))?;
                if read_frames > 0 {
                    if !got_packet {
                        got_packet = true;
                        logging::push(format!(
                            "WASAPI loopback delivered first packet ({read_frames} frames)"
                        ));
                    }
                    let bytes = read_frames as usize * block_align;
                    let mut pcm = converter.convert(&buffer[..bytes]);
                    if !got_audio && pcm.iter().any(|&b| b != 0) {
                        got_audio = true;
                        logging::push("WASAPI loopback: first audible samples captured");
                    }
                    if pcm.iter().all(|&b| b == 0) {
                        fill_dither(&mut pcm, &mut dither_state);
                    }
                    total_bytes += pcm.len() as u64;
                    if !pcm.is_empty() {
                        if !stream.push(generation, &pcm) {
                            logging::push(format!(
                                "PC audio capture: stream ended after {total_bytes} bytes"
                            ));
                            return Ok(());
                        }
                        last_packet = Instant::now();
                    }
                }
            }
            let now = Instant::now();
            let quiet = now.saturating_duration_since(last_packet);
            if quiet >= SILENCE_TRIGGER {
                let frames = silence_frame_count(quiet);
                silence.clear();
                silence.resize(frames * BYTES_PER_FRAME, 0);
                fill_dither(&mut silence, &mut dither_state);
                total_bytes += silence.len() as u64;
                if !stream.push(generation, &silence) {
                    logging::push(format!(
                        "PC audio capture: stream ended after {total_bytes} bytes"
                    ));
                    return Ok(());
                }
                last_packet = now;
            }
            match event.wait_for_event(EVENT_WAIT_MS) {
                Ok(()) => {}
                Err(WasapiError::EventTimeout) => {}
                Err(e) => return Err(format!("Loopback capture stopped: {e}")),
            }
        }
        logging::push(format!(
            "PC audio capture stopped after {total_bytes} bytes"
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn wav_header_describes_48k_stereo_pcm() {
        let h = wav_header();
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(&h[8..12], b"WAVE");
        assert_eq!(&h[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(h[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(h[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(h[22..24].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 48_000);
        assert_eq!(u32::from_le_bytes(h[28..32].try_into().unwrap()), 192_000);
        assert_eq!(u16::from_le_bytes(h[32..34].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes(h[34..36].try_into().unwrap()), 16);
        assert_eq!(&h[36..40], b"data");
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), u32::MAX);
    }

    fn frame_bytes(frames: &[Frame]) -> Vec<u8> {
        let mut out = Vec::with_capacity(frames.len() * BYTES_PER_FRAME);
        for frame in frames {
            out.extend_from_slice(&frame[0].to_le_bytes());
            out.extend_from_slice(&frame[1].to_le_bytes());
        }
        out
    }

    fn ramp_frames(count: usize) -> Vec<Frame> {
        (0..count)
            .map(|i| [i as i16, -(i as i16)])
            .collect()
    }

    #[test]
    fn stream_serves_header_then_live_pcm_and_ends() {
        let stream = Arc::new(AudioStream::new());
        assert!(stream.subscribe().is_none());

        let generation = stream.begin();
        let mut reader = stream.subscribe().unwrap();
        let mut header = [0u8; 44];
        reader.read_exact(&mut header).unwrap();
        assert_eq!(header, wav_header());

        let frames = ramp_frames(TARGET_BUFFER_FRAMES + 100);
        let pcm = frame_bytes(&frames);
        assert!(stream.push(generation, &pcm));
        let mut data = [0u8; 8];
        reader.read_exact(&mut data).unwrap();
        assert_eq!(data, pcm[..8]);

        stream.end(generation);
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
    }

    #[test]
    fn multiple_subscribers_each_receive_the_same_audio() {
        let stream = Arc::new(AudioStream::new());
        let generation = stream.begin();
        let mut first = stream.subscribe().unwrap();
        let mut second = stream.subscribe().unwrap();
        let mut header = [0u8; 44];
        first.read_exact(&mut header).unwrap();
        second.read_exact(&mut header).unwrap();

        let frames = ramp_frames(TARGET_BUFFER_FRAMES + 100);
        let pcm = frame_bytes(&frames);
        assert!(stream.push(generation, &pcm));
        let mut a = [0u8; 8];
        let mut b = [0u8; 8];
        first.read_exact(&mut a).unwrap();
        second.read_exact(&mut b).unwrap();
        assert_eq!(a, pcm[..8]);
        assert_eq!(b, pcm[..8]);
        stream.end(generation);
    }

    #[test]
    fn reader_does_not_fabricate_silence_on_timeout() {
        let stream = Arc::new(AudioStream::new());
        let generation = stream.begin();
        let mut reader = stream.subscribe().unwrap();
        let mut header = [0u8; 44];
        reader.read_exact(&mut header).unwrap();

        let closer = {
            let stream = Arc::clone(&stream);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                stream.end(generation);
            })
        };
        let mut buf = [0xAAu8; 64];
        let n = reader.read(&mut buf).unwrap();
        closer.join().unwrap();
        assert_eq!(n, 0);
        assert!(buf.iter().all(|&b| b == 0xAA));
    }

    #[test]
    fn fresh_connection_starts_at_the_live_point_without_old_audio() {
        let stream = Arc::new(AudioStream::new());
        let generation = stream.begin();
        let old = frame_bytes(&ramp_frames(1000));
        assert!(stream.push(generation, &old));

        let mut reader = stream.subscribe().unwrap();
        let mut header = [0u8; 44];
        reader.read_exact(&mut header).unwrap();

        let live_frames = (100..100 + TARGET_BUFFER_FRAMES + 100)
            .map(|i| [i as i16, -(i as i16)])
            .collect::<Vec<_>>();
        let live = frame_bytes(&live_frames);
        assert!(stream.push(generation, &live));
        let mut out = [0u8; 8];
        reader.read_exact(&mut out).unwrap();
        assert_eq!(out, live[..8]);
        stream.end(generation);
    }

    #[test]
    fn resampler_passes_through_and_interpolates() {
        let mut resampler = Resampler::new();
        let frames = ramp_frames(100);
        let mut buf: VecDeque<Frame> = frames.iter().copied().collect();
        let mut out = vec![0u8; frames.len() * BYTES_PER_FRAME];
        let produced = resampler.produce(&mut buf, &mut out, frames.len(), 1.0);
        assert_eq!(produced, frames.len());
        assert_eq!(out, frame_bytes(&frames));

        let mut resampler = Resampler::new();
        let mut buf: VecDeque<Frame> = [[0, 0], [10, 10]].into_iter().collect();
        let mut out = [0u8; 12];
        assert_eq!(resampler.produce(&mut buf, &mut out, 3, 0.5), 3);
        let samples: Vec<i16> = out
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(samples, vec![0, 0, 5, 5, 10, 10]);

        // Dropping frames from the queue front must shift the read position too.
        let mut resampler = Resampler::new();
        let mut buf: VecDeque<Frame> = ramp_frames(20).into_iter().collect();
        let mut out = [0u8; 8];
        assert_eq!(resampler.produce(&mut buf, &mut out, 2, 1.0), 2);
        resampler.discard_front(5);
        buf.drain(..5);
        let mut next = [0u8; 4];
        assert_eq!(resampler.produce(&mut buf, &mut next, 1, 1.0), 1);
        assert_eq!(i16::from_le_bytes([next[0], next[1]]), 6);
    }

    #[test]
    fn clock_sync_absorbs_long_term_drift_without_growing_latency() {
        for (producer, consumer) in [
            (48_000.0, 48_000.0),
            (48_050.0, 48_000.0),
            (47_950.0, 48_000.0),
        ] {
            let mut clock = ClockSync::new();
            let target = TARGET_BUFFER_FRAMES as f64;
            let max = MAX_BUFFER_FRAMES as f64;
            let mut fill = target;
            let mut min_fill = f64::INFINITY;
            let mut max_fill = 0.0f64;
            let dt = 0.01;
            for _ in 0..60_000 {
                // 10 minutes of simulated playback at 10 ms control ticks.
                clock.adjust(fill.round() as usize, dt);
                fill += producer * dt;
                let consume = consumer * dt / clock.ratio;
                assert!(fill >= consume, "queue starved at ratio {}", clock.ratio);
                fill -= consume;
                assert!(fill <= max, "queue overflowed at ratio {}", clock.ratio);
                min_fill = min_fill.min(fill);
                max_fill = max_fill.max(fill);
            }
            let expected = consumer / producer;
            assert!(
                (clock.ratio - expected).abs() < 0.0005,
                "producer {producer}: ratio {} expected {expected}",
                clock.ratio
            );
            assert!(
                min_fill > target * 0.3 && max_fill < target * 1.8,
                "producer {producer}: fill range {min_fill}..{max_fill}"
            );
        }
    }

    #[test]
    fn silence_frame_count_tracks_time_and_is_capped() {
        assert_eq!(silence_frame_count(Duration::from_millis(20)), 960);
        assert_eq!(
            silence_frame_count(Duration::from_secs(60)),
            SAMPLE_RATE as usize / 5
        );
    }

    #[test]
    fn dither_keeps_silence_non_zero_and_inaudible() {
        let mut pcm = vec![0u8; 4096];
        let mut state = 0x9E37_79B9u32;
        fill_dither(&mut pcm, &mut state);
        assert!(pcm.iter().any(|&b| b != 0));
        let samples: Vec<i16> = pcm
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert!(samples.iter().all(|&s| (1..=4).contains(&s.abs())));
    }

    #[test]
    fn failed_stream_reports_the_error() {
        let stream = Arc::new(AudioStream::new());
        let generation = stream.begin();
        let mut reader = stream.subscribe().unwrap();
        let mut header = [0u8; 44];
        reader.read_exact(&mut header).unwrap();
        stream.fail(generation, "device unplugged".into());
        let mut tail = [0u8; 4];
        assert_eq!(reader.read(&mut tail).unwrap(), 0);
        assert!(!stream.is_active());
        assert_eq!(stream.error().as_deref(), Some("device unplugged"));
    }

    #[test]
    fn converts_float_stereo_to_16_bit_pcm() {
        let mut conv = PcmConverter::new(SampleKind::Float32, 32, 2, 48_000, 8).unwrap();
        let input: Vec<u8> = [0.0f32, 1.0, -1.0, 0.5]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let out = conv.convert(&input);
        let samples: Vec<i16> = out
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(samples, vec![0, 32_767, -32_768, 16_384]);
    }

    #[test]
    fn converts_integer_formats_and_mono() {
        let mut conv = PcmConverter::new(SampleKind::Int, 16, 1, 48_000, 2).unwrap();
        let input: Vec<u8> = [16_384i16, -16_384]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let out = conv.convert(&input);
        let samples: Vec<i16> = out
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(samples, vec![16_384, 16_384, -16_384, -16_384]);

        let mut conv24 = PcmConverter::new(SampleKind::Int, 24, 2, 48_000, 6).unwrap();
        let sample = [0x00u8, 0x00, 0x40]; // 0x400000 = +0.5
        let mut input = Vec::new();
        input.extend_from_slice(&sample);
        input.extend_from_slice(&sample);
        let out = conv24.convert(&input);
        let samples: Vec<i16> = out
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(samples, vec![16_384, 16_384]);
    }

    #[test]
    fn resamples_44k1_to_48k_continuously() {
        let mut conv = PcmConverter::new(SampleKind::Int, 16, 2, 44_100, 4).unwrap();
        let frame = [1000i16, -1000i16];
        let mut input = Vec::new();
        for _ in 0..441 {
            for s in frame {
                input.extend_from_slice(&s.to_le_bytes());
            }
        }
        let out = conv.convert(&input);
        let frames = out.len() / 4;
        // 10 ms at 44.1 kHz is about 480 frames at 48 kHz (one frame waits for the next packet).
        assert!((474..=481).contains(&frames), "{frames} frames");
        let samples: Vec<i16> = out
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(&samples[..2], &[1000, -1000]);
    }
}
