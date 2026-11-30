//! WAV files for the recorder and for playback-transmit. Port of `audiofile.py`. Owner: C.
//!
//! * [`WavRecorder`] writes RX audio (f32 interleaved) to 16-bit PCM WAV as it arrives (hound).
//! * [`read_audio`] reads PCM 8/16/24/32-bit and IEEE float 32/64 WAV, including WAVE_FORMAT_EXTENSIBLE.
//! * [`FilePlayer`] hands out 48 kHz stereo blocks while transmitting (implements [`TxSource`]); it appends a
//!   0.4 s silent tail. It is shared as `Arc<FilePlayer>` between the GUI (gain, position) and the network task.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};

use crate::tci::client::TxSource;

pub const TX_RATE: u32 = 48_000;
pub const TAIL_S: f64 = 0.4;
/// A recording stops by itself after an hour.
pub const MAX_REC_S: f64 = 3600.0;

#[derive(Debug, thiserror::Error)]
pub enum AudioFileError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Wav(#[from] hound::Error),
    /// Python's ValueError messages: "not a WAV file", "WAV file has no audio data", "unsupported WAV header",
    /// "unsupported WAV format (tag N, B bit); use 16-bit PCM", "WAV file is empty".
    #[error("{0}")]
    Format(String),
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `~/Documents/x6100-recordings` (or `~/x6100-recordings` without a Documents folder).
pub fn default_rec_dir() -> PathBuf {
    let home = home_dir();
    let docs = home.join("Documents");
    if docs.is_dir() { docs } else { home }.join("x6100-recordings")
}

/// `x6100_20261126_114530Z_7151.000kHz_LSB.wav` (UTC; mode upper-cased, "UNKNOWN" if empty).
pub fn recording_name(freq_hz: i64, mode: &str, now: Option<DateTime<Utc>>) -> String {
    let t = now.unwrap_or_else(Utc::now).format("%Y%m%d_%H%M%SZ");
    let mode = if mode.is_empty() { "unknown" } else { mode };
    format!(
        "x6100_{t}_{:.3}kHz_{}.wav",
        freq_hz as f64 / 1000.0,
        mode.to_uppercase()
    )
}

/// `folder/name`, or `stem_2.ext`, `stem_3.ext`, ... if it exists.
pub fn unique_path(folder: &Path, name: &str) -> PathBuf {
    let mut p = folder.join(name);
    let n_path = Path::new(name);
    let stem = n_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let suffix = n_path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mut n = 2;
    while p.exists() {
        p = folder.join(format!("{stem}_{n}{suffix}"));
        n += 1;
    }
    p
}

/// Streams f32 interleaved audio into a 16-bit PCM WAV file.
pub struct WavRecorder {
    path: PathBuf,
    rate: u32,
    channels: u16,
    frames: u64,
    writer: Option<hound::WavWriter<BufWriter<File>>>,
}

impl std::fmt::Debug for WavRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WavRecorder")
            .field("path", &self.path)
            .field("frames", &self.frames)
            .finish()
    }
}

impl WavRecorder {
    /// Creates parent directories.
    pub fn new(path: &Path, rate: u32, channels: u16) -> Result<Self, AudioFileError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let spec = hound::WavSpec {
            channels,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let writer = hound::WavWriter::create(path, spec)?;
        Ok(WavRecorder {
            path: path.to_owned(),
            rate,
            channels,
            frames: 0,
            writer: Some(writer),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn seconds(&self) -> f64 {
        self.frames as f64 / f64::from(self.rate)
    }

    /// Clip to -1..1, scale by 32767, drop a trailing partial frame.
    pub fn write(&mut self, samples: &[f32]) -> Result<(), AudioFileError> {
        let ch = usize::from(self.channels.max(1));
        let usable = samples.len() - samples.len() % ch;
        let Some(w) = self.writer.as_mut() else { return Ok(()) };
        for &x in &samples[..usable] {
            // numpy: clip, scale, astype(int16) truncates toward zero
            w.write_sample((x.clamp(-1.0, 1.0) * 32767.0) as i16)?;
        }
        self.frames += (usable / ch) as u64;
        Ok(())
    }

    /// Finalise the header. Idempotent.
    pub fn close(&mut self) -> Result<(), AudioFileError> {
        if let Some(w) = self.writer.take() {
            w.finalize()?;
        }
        Ok(())
    }
}

impl Drop for WavRecorder {
    fn drop(&mut self) {
        if let Err(e) = self.close() {
            tracing::warn!("closing recording {}: {e}", self.path.display());
        }
    }
}

/// Decoded audio: interleaved f32 in -1..1 (NaN/inf replaced as `np.nan_to_num`).
#[derive(Debug, Clone, PartialEq)]
pub struct AudioData {
    pub samples: Vec<f32>,
    pub channels: usize,
    pub rate: u32,
}

impl AudioData {
    pub fn frames(&self) -> usize {
        self.samples.len().checked_div(self.channels).unwrap_or(0)
    }

    /// Sample `ch` of every frame.
    pub fn channel(&self, ch: usize) -> Vec<f32> {
        if self.channels == 0 {
            return Vec::new();
        }
        self.samples.iter().skip(ch).step_by(self.channels).copied().collect()
    }
}

fn format_err(msg: impl Into<String>) -> AudioFileError {
    AudioFileError::Format(msg.into())
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// `np.nan_to_num` for float32.
fn nan_to_num(x: f32) -> f32 {
    if x.is_nan() {
        0.0
    } else if x == f32::INFINITY {
        f32::MAX
    } else if x == f32::NEG_INFINITY {
        f32::MIN
    } else {
        x
    }
}

/// Read a WAV file: PCM 8/16/24/32-bit or IEEE float 32/64-bit, also with the extensible header.
pub fn read_audio(path: &Path) -> Result<AudioData, AudioFileError> {
    let raw = std::fs::read(path)?;
    parse_wav(&raw)
}

/// [`read_audio`] on bytes already in memory.
pub fn parse_wav(raw: &[u8]) -> Result<AudioData, AudioFileError> {
    if raw.len() < 12 || &raw[..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
        return Err(format_err("not a WAV file"));
    }
    let (mut pos, mut fmt, mut data): (usize, Option<&[u8]>, Option<&[u8]>) = (12, None, None);
    while pos + 8 <= raw.len() {
        let cid = &raw[pos..pos + 4];
        let size = u32_at(raw, pos + 4) as usize;
        let start = pos + 8;
        let body = &raw[start..start.saturating_add(size).min(raw.len())];
        match cid {
            b"fmt " => fmt = Some(body),
            b"data" => data = Some(body),
            _ => {}
        }
        pos = start.saturating_add(size).saturating_add(size & 1);
    }
    let (Some(fmt), Some(data)) = (fmt, data) else {
        return Err(format_err("WAV file has no audio data"));
    };
    if fmt.len() < 16 {
        return Err(format_err("WAV file has no audio data"));
    }
    let mut tag = u16_at(fmt, 0);
    let channels = usize::from(u16_at(fmt, 2));
    let rate = u32_at(fmt, 4);
    let bits = u16_at(fmt, 14);
    if tag == 0xFFFE && fmt.len() >= 26 {
        // WAVE_FORMAT_EXTENSIBLE: the real tag is in the sub-format
        tag = u16_at(fmt, 24);
    }
    if channels < 1 || rate < 1000 {
        return Err(format_err("unsupported WAV header"));
    }
    let samples: Vec<f32> = match (tag, bits) {
        (1, 8) => data.iter().map(|&b| (f32::from(b) - 128.0) / 128.0).collect(),
        (1, 16) => data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| f32::from(i16::from_le_bytes(*c)) / 32768.0)
            .collect(),
        (1, 24) => data
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| {
                let v = i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8; // sign-extended
                v as f32 / 8_388_608.0
            })
            .collect(),
        (1, 32) => data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| i32::from_le_bytes(*c) as f32 / 2_147_483_648.0)
            .collect(),
        (3, 32) => data.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect(),
        (3, 64) => data
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| f64::from_le_bytes(*c) as f32)
            .collect(),
        _ => {
            return Err(format_err(format!(
                "unsupported WAV format (tag {tag}, {bits} bit); use 16-bit PCM"
            )))
        }
    };
    let usable = samples.len() - samples.len() % channels;
    if usable == 0 {
        return Err(format_err("WAV file is empty"));
    }
    let samples = samples[..usable].iter().map(|&x| nan_to_num(x)).collect();
    Ok(AudioData {
        samples,
        channels,
        rate,
    })
}

/// Python's `round()` (ties to even).
fn py_round(x: f64) -> f64 {
    x.round_ties_even()
}

/// `np.convolve(a, ones(k) / k, mode="same")`.
fn box_filter_same(a: &[f32], k: usize) -> Vec<f32> {
    let (m, n) = (a.len(), k);
    let mut prefix = Vec::with_capacity(m + 1);
    prefix.push(0.0f64);
    for &x in a {
        prefix.push(prefix.last().copied().unwrap_or(0.0) + f64::from(x));
    }
    // full[j] = sum(a[max(0, j-n+1) ..= min(j, m-1)]) / k; "same" keeps max(m, n) values from (min(m, n)-1)/2
    let start = (m.min(n) - 1) / 2;
    (start..start + m.max(n))
        .map(|j| {
            let lo = (j + 1).saturating_sub(n);
            let hi = (j + 1).min(m);
            let s = if hi > lo { prefix[hi] - prefix[lo] } else { 0.0 };
            (s / k as f64) as f32
        })
        .collect()
}

/// Mix to mono, resample to `target` (box low-pass when reducing, then linear interpolation) and return
/// interleaved stereo.
pub fn to_tx_stereo(audio: &AudioData, target: u32) -> Vec<f32> {
    let ch = audio.channels.max(1);
    let mut mono: Vec<f32> = audio
        .samples
        .chunks_exact(ch)
        .map(|f| (f.iter().map(|&x| f64::from(x)).sum::<f64>() / ch as f64) as f32)
        .collect();
    let (rate, target) = (f64::from(audio.rate), f64::from(target));
    if audio.rate != target as u32 && !mono.is_empty() && rate > 0.0 && target > 0.0 {
        if rate > target {
            let k = py_round(rate / target) as usize;
            if k > 1 {
                mono = box_filter_same(&mono, k);
            }
        }
        let n = (py_round(mono.len() as f64 * target / rate) as usize).max(1);
        let last = mono.len() - 1;
        mono = (0..n)
            .map(|i| {
                let x = i as f64 * (rate / target);
                if x >= last as f64 {
                    return mono[last];
                }
                let j = x.floor() as usize;
                let t = x - j as f64;
                if t == 0.0 {
                    mono[j]
                } else {
                    (f64::from(mono[j]) + (f64::from(mono[j + 1]) - f64::from(mono[j])) * t) as f32
                }
            })
            .collect();
    }
    mono.iter().flat_map(|&x| [x, x]).collect()
}

#[derive(Debug)]
struct PlayerState {
    pos: usize,
    gain: f32,
}

/// TX audio from a file; `gain` (0..1) can change while it plays. Interior mutability (Mutex), use via `Arc`.
pub struct FilePlayer {
    /// interleaved stereo at `rate`
    data: Vec<f32>,
    /// silent frames after the audio
    tail: usize,
    rate: u32,
    state: Mutex<PlayerState>,
}

impl std::fmt::Debug for FilePlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilePlayer")
            .field("rate", &self.rate)
            .finish_non_exhaustive()
    }
}

impl FilePlayer {
    pub const DEFAULT_GAIN: f32 = 0.6;

    pub fn new(audio: &AudioData, gain: f32, target: u32) -> Self {
        FilePlayer {
            data: to_tx_stereo(audio, target),
            tail: (TAIL_S * f64::from(target)) as usize,
            rate: target,
            state: Mutex::new(PlayerState { pos: 0, gain }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PlayerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Silent frames appended after the audio.
    pub fn tail(&self) -> usize {
        self.tail
    }

    /// Frames of audio (without the tail).
    pub fn total(&self) -> usize {
        self.data.len() / 2
    }

    pub fn seconds(&self) -> f64 {
        self.total() as f64 / f64::from(self.rate)
    }

    pub fn position_s(&self) -> f64 {
        self.lock().pos.min(self.total()) as f64 / f64::from(self.rate)
    }

    /// True once the audio and the silent tail were handed out.
    pub fn done(&self) -> bool {
        self.lock().pos >= self.total() + self.tail
    }

    pub fn gain(&self) -> f32 {
        self.lock().gain
    }

    pub fn set_gain(&self, gain: f32) {
        self.lock().gain = gain;
    }
}

impl TxSource for FilePlayer {
    /// Next `frames` stereo frames (zeros past the end), times gain, clipped to -1..1; advances by `frames`.
    fn read_frames(&self, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; frames * 2];
        let gain = {
            let mut st = self.lock();
            let start = st.pos.min(self.total());
            let take = frames.min(self.total() - start);
            out[..take * 2].copy_from_slice(&self.data[start * 2..(start + take) * 2]);
            st.pos = st.pos.saturating_add(frames);
            st.gain
        };
        for x in &mut out {
            *x = (*x * gain).clamp(-1.0, 1.0);
        }
        out
    }
}
