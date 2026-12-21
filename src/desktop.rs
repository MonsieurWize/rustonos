//! Streams this PC's system audio to Sonos.
//!
//! On Windows, the capture thread records the default playback device in loopback mode
//! (WASAPI shared mode, converted to 48 kHz stereo 16-bit PCM) and pushes it into a small
//! live ring buffer. The media server serves that buffer as an endless WAV stream at
//! `/stream.wav`, which the active speaker plays without touching the library or queue.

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

/// Keep at most a quarter second of unconsumed audio so a late connection stays live.
const MAX_BUFFER_MS: usize = 250;
const MAX_BUFFER_BYTES: usize = SAMPLE_RATE as usize * BYTES_PER_FRAME * MAX_BUFFER_MS / 1000;
/// When no audio is playing Windows may not deliver packets; pad with 20 ms of silence.
const SILENCE_MS: usize = 20;
const SILENCE_BYTES: usize = SAMPLE_RATE as usize * BYTES_PER_FRAME * SILENCE_MS / 1000;
const READ_WAIT: Duration = Duration::from_millis(SILENCE_MS as u64);

struct StreamState {
    buf: VecDeque<u8>,
    active: bool,
    generation: u64,
    error: Option<String>,
}

/// Thread-safe live PCM buffer shared between the capture thread and the HTTP stream readers.
pub struct AudioStream {
    state: Mutex<StreamState>,
    cv: Condvar,
}

impl AudioStream {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(StreamState {
                buf: VecDeque::with_capacity(MAX_BUFFER_BYTES),
                active: false,
                generation: 0,
                error: None,
            }),
            cv: Condvar::new(),
        }
    }

    /// Resets the buffer and marks a new capture session as live.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn begin(&self) -> u64 {
        let mut st = self.lock();
        st.generation = st.generation.wrapping_add(1);
        st.buf.clear();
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
        if bytes.len() >= MAX_BUFFER_BYTES {
            st.buf.clear();
            st.buf
                .extend(&bytes[bytes.len() - MAX_BUFFER_BYTES..]);
        } else {
            st.buf.extend(bytes);
            let excess = st.buf.len().saturating_sub(MAX_BUFFER_BYTES);
            if excess > 0 {
                st.buf.drain(..excess);
            }
        }
        self.cv.notify_all();
        true
    }

    /// Normal end of a capture session: connected readers reach EOF immediately.
    pub fn end(&self, generation: u64) {
        let mut st = self.lock();
        if st.generation == generation {
            st.active = false;
            st.buf.clear();
            self.cv.notify_all();
        }
    }

    /// Unexpected capture failure; remembers the reason so the UI can report it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn fail(&self, generation: u64, message: String) {
        let mut st = self.lock();
        if st.generation == generation {
            st.active = false;
            st.buf.clear();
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

    pub fn subscribe(self: &Arc<Self>) -> Option<StreamReader> {
        let st = self.lock();
        if !st.active {
            return None;
        }
        Some(StreamReader {
            stream: Arc::clone(self),
            generation: st.generation,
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

/// Reader for `/stream.wav`: WAV header followed by live PCM, with silence padding.
pub struct StreamReader {
    stream: Arc<AudioStream>,
    generation: u64,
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
            if !st.buf.is_empty() {
                let (first, second) = st.buf.as_slices();
                let first_n = first.len().min(out.len());
                out[..first_n].copy_from_slice(&first[..first_n]);
                let mut copied = first_n;
                if copied < out.len() {
                    let second_n = second.len().min(out.len() - copied);
                    out[copied..copied + second_n].copy_from_slice(&second[..second_n]);
                    copied += second_n;
                }
                st.buf.drain(..copied);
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

/// Canonical 44-byte WAV header for an endless 48 kHz / stereo / 16-bit PCM stream.
fn wav_header() -> [u8; 44] {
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
    use super::{AudioStream, BITS, CHANNELS, SAMPLE_RATE};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::Arc;
    use wasapi::{
        AudioCaptureClient, DeviceEnumerator, Direction, Handle, SampleType, StreamMode,
        WaveFormat, WasapiError, initialize_mta,
    };

    pub fn run(
        stream: Arc<AudioStream>,
        generation: u64,
        stop: Arc<AtomicBool>,
        ready: Sender<Result<(), String>>,
    ) {
        let result = capture(&stream, generation, &stop, &ready);
        if let Err(err) = result {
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
            .get_default_device(Direction::Render)
            .map_err(|e| format!("No default playback device: {e}"))?;
        let mut client = device
            .get_iaudioclient()
            .map_err(|e| format!("Could not open the playback device: {e}"))?;

        let format = WaveFormat::new(
            BITS as usize,
            BITS as usize,
            SampleType::Int,
            SAMPLE_RATE as usize,
            CHANNELS as usize,
            None,
        );
        let (default_period, _) = client
            .get_device_period()
            .map_err(|e| format!("Could not read the audio period: {e}"))?;
        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: default_period,
        };
        client
            .initialize_client(&format, Direction::Capture, mode, None)
            .map_err(|e| format!("Could not open loopback capture: {e}"))?;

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
        ready
            .send(Ok(()))
            .map_err(|_| "PC audio capture was cancelled.".to_string())?;

        let result = capture_packets(
            stream,
            generation,
            stop,
            &event,
            &capture_client,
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
        buffer: &mut Vec<u8>,
        block_align: usize,
    ) -> Result<(), String> {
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
                    let bytes = read_frames as usize * block_align;
                    if !stream.push(generation, &buffer[..bytes]) {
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
}
