//! Audio in/out via cpal. Everything degrades gracefully if no device is available. Port of `gui/audio.py`
//! (plus the RX-side of the recorder, which in Python lived in `MainWindow._on_rx_audio`). Owner: D.
//!
//! Threading: `cpal::Stream` is not `Send` on every platform, so the streams stay in [`RxAudio`] / [`MicSource`]
//! owned by the iced App (GUI thread). What crosses threads are the `Send + Sync` halves:
//! * [`RxFeed`] — given to the worker as its `RxAudioSink`; buffers for playback (drops data rather than build
//!   up latency, ~200 ms max) and writes to the active [`WavRecorder`], if any.
//! * [`MicTx`] — the microphone buffer as a `TxSource` (mono captured, returned as stereo; keeps at most ~1 s).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use x6100_core::audiofile::{self, WavRecorder, MAX_REC_S};
use x6100_core::tci::TxSource;

use crate::worker::RxAudioSink;

pub const DEFAULT_RATE: u32 = 48_000;
pub const DEFAULT_VOLUME: f32 = 0.8;
/// RX playback buffer: ~200 ms (Python `setBufferSize(rate * 2 * 4 // 5)` bytes).
const PLAYBACK_BUFFER_S: f64 = 0.2;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// True if cpal finds a default output device (Python `AVAILABLE`).
pub fn output_available() -> bool {
    cpal::default_host().default_output_device().is_some()
}

/// True if cpal finds a default input device.
pub fn input_available() -> bool {
    cpal::default_host().default_input_device().is_some()
}

/// Recording finished: where, and how long.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordingDone {
    pub path: PathBuf,
    pub seconds: f64,
}

/// The feed stopped a recording on its own (sample-rate change, write error, time limit). `message` is the Python
/// status-bar text ("Recording stopped: ...").
#[derive(Debug, Clone, PartialEq)]
pub struct RecordingStopped {
    pub done: Option<RecordingDone>,
    pub message: String,
}

/// Playback half of the feed (shared with the cpal output callback).
struct Playback {
    /// interleaved stereo f32
    buf: VecDeque<f32>,
    /// rate of the open output stream (0 = no stream: RX audio is not buffered)
    rate: u32,
    gain: f32,
}

#[derive(Default)]
struct Recording {
    /// Armed: create the recorder in this folder with the first block's sample rate; the file name (UTC time,
    /// frequency, mode) is also made then, from `tuning` (Python `_on_rx_audio`).
    armed: Option<PathBuf>,
    /// The latest frequency and mode the app has seen (for the file name).
    tuning: (i64, String),
    recorder: Option<WavRecorder>,
    stopped: Option<RecordingStopped>,
}

impl Recording {
    fn active(&self) -> bool {
        self.armed.is_some() || self.recorder.is_some()
    }

    /// Close the recorder (if any) and disarm.
    fn finish(&mut self) -> Option<RecordingDone> {
        self.armed = None;
        let mut rec = self.recorder.take()?;
        if let Err(e) = rec.close() {
            tracing::warn!("closing {}: {e}", rec.path().display());
        }
        Some(RecordingDone {
            path: rec.path().to_owned(),
            seconds: rec.seconds(),
        })
    }

    fn stop_with(&mut self, message: String) {
        let done = self.finish();
        self.stopped = Some(RecordingStopped { done, message });
    }

    fn write(&mut self, samples: &[f32], rate: u32) {
        if let Some(dir) = self.armed.take() {
            let path = audiofile::unique_path(&dir, &audiofile::recording_name(self.tuning.0, &self.tuning.1, None));
            match WavRecorder::new(&path, rate, 2) {
                Ok(rec) => self.recorder = Some(rec),
                Err(e) => return self.stop_with(format!("Recording stopped: {e}")),
            }
        }
        let Some(rec) = self.recorder.as_mut() else { return };
        if rec.rate() != rate {
            return self.stop_with("Recording stopped: the radio changed its audio sample rate".into());
        }
        if let Err(e) = rec.write(samples) {
            return self.stop_with(format!("Recording stopped: {e}"));
        }
        if rec.seconds() >= MAX_REC_S {
            self.stop_with(format!("Recording stopped after {} minutes", (MAX_REC_S / 60.0) as i64));
        }
    }
}

/// Worker-side half of RX audio (playback buffer + recorder tap). Cheap `Clone`.
#[derive(Clone)]
pub struct RxFeed {
    playback: Arc<Mutex<Playback>>,
    recording: Arc<Mutex<Recording>>,
    last_rate: Arc<std::sync::atomic::AtomicU32>,
}

impl RxFeed {
    pub fn new() -> Self {
        Self {
            playback: Arc::new(Mutex::new(Playback {
                buf: VecDeque::new(),
                rate: 0,
                gain: DEFAULT_VOLUME,
            })),
            recording: Arc::new(Mutex::new(Recording::default())),
            last_rate: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        }
    }

    /// Start recording into the folder `dir`; the WAV file is created when the first RX block arrives, with that
    /// block's sample rate and a name from the time, frequency and mode at that moment (Python created the
    /// recorder lazily in `_on_rx_audio`). Replaces and closes a previous recording.
    pub fn arm_recording(&self, dir: PathBuf) {
        let mut r = lock(&self.recording);
        r.finish();
        r.stopped = None;
        r.armed = Some(dir);
    }

    /// The radio's current frequency and mode, used to name a recording when its file opens.
    pub fn set_tuning(&self, freq_hz: i64, mode: &str) {
        let mut r = lock(&self.recording);
        if r.tuning.0 != freq_hz || r.tuning.1 != mode {
            r.tuning = (freq_hz, mode.to_owned());
        }
    }

    /// Stop and close the recorder (None if nothing was written yet).
    pub fn stop_recording(&self) -> Option<RecordingDone> {
        lock(&self.recording).finish()
    }

    /// Path of the file being written, once the first block arrived.
    pub fn recording_path(&self) -> Option<PathBuf> {
        lock(&self.recording).recorder.as_ref().map(|r| r.path().to_owned())
    }

    /// Seconds recorded so far, if recording.
    pub fn recording_seconds(&self) -> Option<f64> {
        let r = lock(&self.recording);
        match (&r.recorder, &r.armed) {
            (Some(rec), _) => Some(rec.seconds()),
            (None, Some(_)) => Some(0.0),
            _ => None,
        }
    }

    /// If the feed stopped the recording by itself (rate change, error, MAX_REC_S), why; poll from a GUI tick.
    pub fn take_stopped(&self) -> Option<RecordingStopped> {
        lock(&self.recording).stopped.take()
    }

    /// Sample rate of the most recent RX block (0 before any).
    pub fn last_rate(&self) -> u32 {
        self.last_rate.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn set_output(&self, rate: u32) {
        let mut p = lock(&self.playback);
        p.rate = rate;
        p.buf.clear();
    }

    fn set_gain(&self, gain: f32) {
        lock(&self.playback).gain = gain;
    }
}

impl Default for RxFeed {
    fn default() -> Self {
        Self::new()
    }
}

impl RxAudioSink for RxFeed {
    fn push(&self, samples: &[f32], sample_rate: u32) {
        self.last_rate.store(sample_rate, std::sync::atomic::Ordering::Relaxed);
        {
            let mut p = lock(&self.playback);
            // a different rate waits for RxAudio::follow_rate to reopen the output
            if p.rate == sample_rate && p.rate != 0 {
                let cap = (f64::from(p.rate) * 2.0 * PLAYBACK_BUFFER_S) as usize;
                if p.buf.len() + samples.len() <= cap {
                    p.buf.extend(samples.iter().copied()); // drop rather than build up latency
                }
            }
        }
        let mut r = lock(&self.recording);
        if r.active() {
            r.write(samples, sample_rate);
        }
    }
}

/// Linear-interpolating rate converter for one stream of frames (used only when the device refuses our rate).
struct Resampler {
    /// input frames per output frame
    step: f64,
    pos: f64,
    a: Vec<f32>,
    b: Vec<f32>,
}

impl Resampler {
    fn new(channels: usize, in_rate: u32, out_rate: u32) -> Self {
        Self {
            step: f64::from(in_rate) / f64::from(out_rate.max(1)),
            pos: 1.0,
            a: vec![0.0; channels],
            b: vec![0.0; channels],
        }
    }

    /// Produce one output frame into `out`, pulling input frames with `next` (which fills its slice, with
    /// silence on underrun).
    fn next_frame(&mut self, out: &mut [f32], mut next: impl FnMut(&mut [f32])) {
        while self.pos >= 1.0 {
            std::mem::swap(&mut self.a, &mut self.b);
            next(&mut self.b);
            self.pos -= 1.0;
        }
        let t = self.pos as f32;
        for ((o, a), b) in out.iter_mut().zip(&self.a).zip(&self.b) {
            *o = a + (b - a) * t;
        }
        self.pos += self.step;
    }
}

/// Plays the radio's RX audio (GUI-thread owner of the cpal output stream).
pub struct RxAudio {
    feed: RxFeed,
    stream: Option<cpal::Stream>,
    rate: u32,
    volume: f32,
    muted: bool,
}

impl RxAudio {
    pub fn new(feed: RxFeed) -> Self {
        Self {
            feed,
            stream: None,
            rate: 0,
            volume: DEFAULT_VOLUME,
            muted: false,
        }
    }

    pub fn feed(&self) -> &RxFeed {
        &self.feed
    }

    /// Open the default output at `rate` (stereo f32). False if unavailable.
    pub fn start(&mut self, rate: u32) -> bool {
        self.stop();
        match open_output(&self.feed, rate) {
            Ok(stream) => {
                self.stream = Some(stream);
                self.rate = rate;
                self.feed.set_output(rate);
                self.apply_volume();
                true
            }
            Err(e) => {
                tracing::warn!("RX audio output unavailable: {e}");
                false
            }
        }
    }

    pub fn stop(&mut self) {
        self.feed.set_output(0);
        self.stream = None; // dropping the cpal stream closes it
    }

    /// Restart at the feed's latest sample rate if it changed (call from a GUI tick).
    pub fn follow_rate(&mut self) {
        let rate = self.feed.last_rate();
        if self.stream.is_some() && rate != 0 && rate != self.rate {
            self.start(rate);
        }
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v;
        self.apply_volume();
    }

    pub fn muted(&self) -> bool {
        self.muted
    }

    pub fn set_muted(&mut self, m: bool) {
        self.muted = m;
        self.apply_volume();
    }

    fn apply_volume(&self) {
        self.feed.set_gain(if self.muted { 0.0 } else { self.volume });
    }
}

fn open_output(feed: &RxFeed, rate: u32) -> Result<cpal::Stream, String> {
    let device = cpal::default_host().default_output_device().ok_or("no output device")?;
    let wanted = cpal::StreamConfig {
        channels: 2,
        sample_rate: rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let stream = match build_output(&device, wanted, rate, feed) {
        Ok(s) => s,
        Err(first) => {
            // the device refuses stereo f32 at the radio's rate: use its own config and convert
            let default = device.default_output_config().map_err(|e| format!("{first}; {e}"))?;
            if default.sample_format() != cpal::SampleFormat::F32 {
                return Err(format!(
                    "{first}; the default output format is {:?}",
                    default.sample_format()
                ));
            }
            build_output(&device, default.config(), rate, feed).map_err(|e| format!("{first}; {e}"))?
        }
    };
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn build_output(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    src_rate: u32,
    feed: &RxFeed,
) -> Result<cpal::Stream, cpal::Error> {
    let playback = Arc::clone(&feed.playback);
    let channels = usize::from(config.channels.max(1));
    let mut resampler = Resampler::new(2, src_rate, config.sample_rate);
    let direct = channels == 2 && config.sample_rate == src_rate;
    let mut frame = [0.0f32; 2];
    device.build_output_stream::<f32, _, _>(
        config,
        move |out: &mut [f32], _| {
            let mut p = lock(&playback);
            let gain = p.gain;
            if direct {
                for s in out.iter_mut() {
                    *s = p.buf.pop_front().unwrap_or(0.0) * gain;
                }
                return;
            }
            for chunk in out.chunks_mut(channels) {
                resampler.next_frame(&mut frame, |f| {
                    for s in f.iter_mut() {
                        *s = p.buf.pop_front().unwrap_or(0.0);
                    }
                });
                match chunk.len() {
                    1 => chunk[0] = (frame[0] + frame[1]) * 0.5 * gain,
                    _ => {
                        for (i, s) in chunk.iter_mut().enumerate() {
                            *s = frame[i % 2] * gain;
                        }
                    }
                }
            }
        },
        |e| tracing::warn!("RX audio output error: {e}"),
        None,
    )
}

/// Network-side half of the microphone: a `TxSource`.
#[derive(Clone)]
pub struct MicTx {
    buf: Arc<Mutex<VecDeque<f32>>>,
}

impl MicTx {
    fn new() -> Self {
        Self {
            buf: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    /// Append captured mono samples, keeping at most `keep` (~1 s).
    fn append(&self, mono: &[f32], keep: usize) {
        let mut b = lock(&self.buf);
        b.extend(mono.iter().copied());
        let excess = b.len().saturating_sub(keep);
        b.drain(..excess);
    }

    fn clear(&self) {
        lock(&self.buf).clear();
    }
}

impl TxSource for MicTx {
    /// `frames` mono samples (zero-padded) duplicated to stereo.
    fn read_frames(&self, frames: usize) -> Vec<f32> {
        let mut b = lock(&self.buf);
        let mut out = Vec::with_capacity(frames * 2);
        for _ in 0..frames {
            let v = b.pop_front().unwrap_or(0.0);
            out.push(v);
            out.push(v);
        }
        out
    }
}

/// Captures the default microphone as mono f32 (GUI-thread owner of the cpal input stream).
pub struct MicSource {
    tx: MicTx,
    stream: Option<cpal::Stream>,
}

impl MicSource {
    pub fn new() -> Self {
        Self {
            tx: MicTx::new(),
            stream: None,
        }
    }

    /// Open the default input at `rate` (idempotent). False if unavailable.
    pub fn start(&mut self, rate: u32) -> bool {
        if self.stream.is_some() {
            return true;
        }
        match open_input(&self.tx, rate) {
            Ok(stream) => {
                self.stream = Some(stream);
                true
            }
            Err(e) => {
                tracing::warn!("microphone unavailable: {e}");
                false
            }
        }
    }

    /// Close the input and clear the buffer.
    pub fn stop(&mut self) {
        self.stream = None;
        self.tx.clear();
    }

    /// The `TxSource` to hand to the worker while keyed with the PC microphone.
    pub fn tx_source(&self) -> Arc<dyn TxSource> {
        Arc::new(self.tx.clone())
    }
}

impl Default for MicSource {
    fn default() -> Self {
        Self::new()
    }
}

fn open_input(tx: &MicTx, rate: u32) -> Result<cpal::Stream, String> {
    let device = cpal::default_host().default_input_device().ok_or("no input device")?;
    let wanted = cpal::StreamConfig {
        channels: 1,
        sample_rate: rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let stream = match build_input(&device, wanted, rate, tx) {
        Ok(s) => s,
        Err(first) => {
            let default = device.default_input_config().map_err(|e| format!("{first}; {e}"))?;
            if default.sample_format() != cpal::SampleFormat::F32 {
                return Err(format!(
                    "{first}; the default input format is {:?}",
                    default.sample_format()
                ));
            }
            build_input(&device, default.config(), rate, tx).map_err(|e| format!("{first}; {e}"))?
        }
    };
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn build_input(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    target_rate: u32,
    tx: &MicTx,
) -> Result<cpal::Stream, cpal::Error> {
    let tx = tx.clone();
    let channels = usize::from(config.channels.max(1));
    let direct = channels == 1 && config.sample_rate == target_rate;
    let keep = target_rate as usize; // keep at most ~1 s
                                     // mono at the device rate -> mono at target_rate: input frames per output frame
    let step = f64::from(config.sample_rate) / f64::from(target_rate.max(1));
    let (mut prev, mut pos) = (0.0f32, 0.0f64);
    let mut mono = Vec::new();
    device.build_input_stream::<f32, _, _>(
        config,
        move |data: &[f32], _| {
            if direct {
                tx.append(data, keep);
                return;
            }
            mono.clear();
            for frame in data.chunks(channels) {
                let cur = frame.iter().sum::<f32>() / frame.len() as f32;
                while pos < 1.0 {
                    mono.push(prev + (cur - prev) * pos as f32);
                    pos += step;
                }
                pos -= 1.0;
                prev = cur;
            }
            tx.append(&mono, keep);
        },
        |e| tracing::warn!("microphone error: {e}"),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_tx_pads_and_duplicates_to_stereo() {
        let tx = MicTx::new();
        tx.append(&[0.1, 0.2, 0.3], 48_000);
        assert_eq!(tx.read_frames(2), vec![0.1, 0.1, 0.2, 0.2]);
        assert_eq!(tx.read_frames(3), vec![0.3, 0.3, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn mic_tx_keeps_at_most_one_second() {
        let tx = MicTx::new();
        tx.append(&vec![0.5; 70_000], 48_000);
        assert_eq!(lock(&tx.buf).len(), 48_000);
    }

    #[test]
    fn feed_buffers_only_for_an_open_output_and_drops_when_full() {
        let feed = RxFeed::new();
        feed.push(&[0.1; 960], 48_000);
        assert!(lock(&feed.playback).buf.is_empty());
        assert_eq!(feed.last_rate(), 48_000);
        feed.set_output(48_000);
        for _ in 0..100 {
            feed.push(&[0.1; 960], 48_000);
        }
        let len = lock(&feed.playback).buf.len();
        assert!(len <= 19_200 && len > 18_000, "{len}");
        feed.push(&[0.1; 960], 24_000); // other rate: not buffered
        assert_eq!(lock(&feed.playback).buf.len(), len);
    }

    #[test]
    fn recording_is_named_from_the_tuning_when_the_first_block_arrives() {
        let dir = std::env::temp_dir().join(format!("x6100-rec-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let feed = RxFeed::new();
        feed.set_tuning(7_074_000, "usb");
        feed.arm_recording(dir.clone());
        assert_eq!(feed.recording_path(), None);
        feed.set_tuning(14_074_000, "cw"); // retuned after REC, before audio
        feed.push(&[0.0; 960], 48_000);
        let path = feed.recording_path().unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.ends_with("_14074.000kHz_CW.wav"), "{name}");
        assert_eq!(path.parent(), Some(dir.as_path()));
        let done = feed.stop_recording().unwrap();
        assert_eq!(done.path, path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resampler_identity_and_halving() {
        let mut r = Resampler::new(1, 48_000, 48_000);
        let mut input = (1..=4).map(|v| v as f32);
        let mut out = [0.0];
        let got: Vec<f32> = (0..4)
            .map(|_| {
                r.next_frame(&mut out, |f| f[0] = input.next().unwrap_or(0.0));
                out[0]
            })
            .collect();
        assert_eq!(got, [0.0, 1.0, 2.0, 3.0]); // one frame of delay
        let mut r = Resampler::new(1, 48_000, 24_000);
        let mut input = (1..=8).map(|v| v as f32);
        let got: Vec<f32> = (0..3)
            .map(|_| {
                r.next_frame(&mut out, |f| f[0] = input.next().unwrap_or(0.0));
                out[0]
            })
            .collect();
        assert_eq!(got, [0.0, 2.0, 4.0]);
    }
}
