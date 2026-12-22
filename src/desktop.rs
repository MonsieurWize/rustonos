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
use std::time::Duration;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const BITS: u16 = 16;
pub const BYTES_PER_FRAME: usize = (CHANNELS as usize) * (BITS as usize / 8);

/// Sonos keeps some audio in store; a short burst helps bridge Wi-Fi hiccups.
const MAX_BUFFER_MS: usize = 400;
const MAX_BUFFER_BYTES: usize = SAMPLE_RATE as usize * BYTES_PER_FRAME * MAX_BUFFER_MS / 1000;
/// WASAPI loopback delivers nothing while the PC is silent; pad with 20 ms of silence.
const SILENCE_MS: usize = 20;
const SILENCE_BYTES: usize = SAMPLE_RATE as usize * BYTES_PER_FRAME * SILENCE_MS / 1000;
const READ_WAIT: Duration = Duration::from_millis(SILENCE_MS as u64);

struct ClientState {
    id: u64,
    buf: VecDeque<u8>,
}

struct StreamState {
    active: bool,
    generation: u64,
    error: Option<String>,
    history: VecDeque<u8>,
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
                history: VecDeque::with_capacity(MAX_BUFFER_BYTES),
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
        st.history.clear();
        st.clients.clear();
        st.active = true;
        st.error = None;
        self.cv.notify_all();
        st.generation
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn push(&self, generation: u64, bytes: &[u8]) -> bool {
        let mut st = self.lock();
        if !st.active || st.generation != generation {
            return false;
        }
        append_capped(&mut st.history, bytes);
        for client in &mut st.clients {
            append_capped(&mut client.buf, bytes);
        }
        self.cv.notify_all();
        true
    }

    /// Normal end of a capture session: connected readers reach EOF immediately.
    pub fn end(&self, generation: u64) {
        let mut st = self.lock();
        if st.generation == generation {
            st.active = false;
            st.history.clear();
            st.clients.clear();
            self.cv.notify_all();
        }
    }

    /// Closes the stream for good, including readers that outlive a capture session.
    pub fn close(&self) {
        let mut st = self.lock();
        st.active = false;
        st.history.clear();
        st.clients.clear();
        self.cv.notify_all();
    }

    /// Unexpected capture failure; remembers the reason so the UI can report it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn fail(&self, generation: u64, message: String) {
        let mut st = self.lock();
        if st.generation == generation {
            st.active = false;
            st.history.clear();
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

    /// Adds a listener with its own queue, primed with the recent burst.
    pub fn subscribe(self: &Arc<Self>) -> Option<StreamReader> {
        let mut st = self.lock();
        if !st.active {
            return None;
        }
        let id = st.next_client;
        st.next_client = st.next_client.wrapping_add(1);
        let buf = st.history.clone();
        st.clients.push(ClientState { id, buf });
        Some(StreamReader {
            stream: Arc::clone(self),
            generation: st.generation,
            id,
            header: wav_header(),
            header_pos: 0,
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

fn append_capped(buf: &mut VecDeque<u8>, bytes: &[u8]) {
    if bytes.len() >= MAX_BUFFER_BYTES {
        buf.clear();
        buf.extend(&bytes[bytes.len() - MAX_BUFFER_BYTES..]);
        return;
    }
    buf.extend(bytes);
    let excess = buf.len().saturating_sub(MAX_BUFFER_BYTES);
    if excess > 0 {
        buf.drain(..excess);
    }
}

/// Reader for `/stream.wav`: WAV header followed by live PCM, with silence padding.
pub struct StreamReader {
    stream: Arc<AudioStream>,
    generation: u64,
    id: u64,
    header: [u8; 44],
    header_pos: usize,
}

impl Read for StreamReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.header_pos < self.header.len() {
            let n = (self.header.len() - self.header_pos).min(out.len());
            out[..n].copy_from_slice(&self.header[self.header_pos..self.header_pos + n]);
            self.header_pos += n;
            return Ok(n);
        }

        let mut st = self.stream.lock();
        loop {
            if !st.active || st.generation != self.generation {
                return Ok(0);
            }
            let copied = {
                let Some(client) = st.clients.iter_mut().find(|c| c.id == self.id) else {
                    return Ok(0);
                };
                if client.buf.is_empty() {
                    0
                } else {
                    let (first, second) = client.buf.as_slices();
                    let first_n = first.len().min(out.len());
                    out[..first_n].copy_from_slice(&first[..first_n]);
                    let mut copied = first_n;
                    if copied < out.len() {
                        let second_n = second.len().min(out.len() - copied);
                        out[copied..copied + second_n].copy_from_slice(&second[..second_n]);
                        copied += second_n;
                    }
                    client.buf.drain(..copied);
                    copied
                }
            };
            if copied > 0 {
                return Ok(copied);
            }
            let (guard, timeout) = self
                .stream
                .cv
                .wait_timeout(st, READ_WAIT)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if timeout.timed_out() {
                if !st.active || st.generation != self.generation {
                    return Ok(0);
                }
                let n = out.len().min(SILENCE_BYTES);
                out[..n].fill(0);
                return Ok(n);
            }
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

#[cfg(windows)]
mod windows_capture {
    use super::{AudioStream, PcmConverter, SampleKind};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::Arc;
    use crate::logging;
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
        let mut got_packet = false;
        let mut got_audio = false;
        let mut total_bytes = 0u64;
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
                    let pcm = converter.convert(&buffer[..bytes]);
                    if !got_audio && pcm.iter().any(|&b| b != 0) {
                        got_audio = true;
                        logging::push("WASAPI loopback: first audible samples captured");
                    }
                    total_bytes += pcm.len() as u64;
                    if !pcm.is_empty() && !stream.push(generation, &pcm) {
                        logging::push(format!(
                            "PC audio capture: stream ended after {total_bytes} bytes"
                        ));
                        return Ok(());
                    }
                }
            }
            match event.wait_for_event(50) {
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

    #[test]
    fn stream_serves_header_then_live_pcm_and_ends() {
        let stream = Arc::new(AudioStream::new());
        assert!(stream.subscribe().is_none());

        let generation = stream.begin();
        let mut reader = stream.subscribe().unwrap();
        let mut header = [0u8; 44];
        reader.read_exact(&mut header).unwrap();
        assert_eq!(header, wav_header());

        let pcm = [1u8, 2, 3, 4, 5, 6, 7, 8];
        assert!(stream.push(generation, &pcm));
        let mut data = [0u8; 8];
        reader.read_exact(&mut data).unwrap();
        assert_eq!(data, pcm);

        stream.end(generation);
        let mut tail = [0u8; 4];
        assert_eq!(reader.read(&mut tail).unwrap(), 0);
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

        let pcm = [9u8, 8, 7, 6, 5, 4, 3, 2];
        assert!(stream.push(generation, &pcm));
        let mut a = [0u8; 8];
        let mut b = [0u8; 8];
        first.read_exact(&mut a).unwrap();
        second.read_exact(&mut b).unwrap();
        assert_eq!(a, pcm);
        assert_eq!(b, pcm);
        stream.end(generation);
    }

    #[test]
    fn active_stream_pads_silence_when_nothing_is_playing() {
        let stream = Arc::new(AudioStream::new());
        let generation = stream.begin();
        let mut reader = stream.subscribe().unwrap();
        let mut header = [0u8; 44];
        reader.read_exact(&mut header).unwrap();

        let mut silence = [0xAAu8; 64];
        let n = reader.read(&mut silence).unwrap();
        assert!(n > 0);
        assert!(silence[..n].iter().all(|&b| b == 0));
        stream.end(generation);
    }

    #[test]
    fn ring_buffer_keeps_only_the_latest_audio() {
        let stream = Arc::new(AudioStream::new());
        let generation = stream.begin();
        let bytes: Vec<u8> = (0..MAX_BUFFER_BYTES + 10)
            .map(|i| (i % 251) as u8)
            .collect();
        assert!(stream.push(generation, &bytes));

        let mut reader = stream.subscribe().unwrap();
        let mut header = [0u8; 44];
        reader.read_exact(&mut header).unwrap();
        let mut out = vec![0u8; MAX_BUFFER_BYTES];
        reader.read_exact(&mut out).unwrap();
        assert_eq!(out, bytes[10..]);
        stream.end(generation);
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
