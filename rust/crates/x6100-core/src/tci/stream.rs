//! TCI binary frames: a 64-byte little-endian header followed by samples. Port of `tci/stream.py`. Owner: A.
//!
//! Header (16 x u32): receiver, sample_rate, format, codec, crc, length, type, reserved[9]. `length` counts
//! samples of every channel. Audio is always stereo, interleaved.

pub const HEADER_SIZE: usize = 64;

pub const STREAM_IQ: u32 = 0;
pub const STREAM_RX_AUDIO: u32 = 1;
pub const STREAM_TX_AUDIO: u32 = 2;
pub const STREAM_TX_CHRONO: u32 = 3;

pub const FORMAT_INT16: u32 = 0;
pub const FORMAT_INT24: u32 = 1;
pub const FORMAT_INT32: u32 = 2;
pub const FORMAT_FLOAT32: u32 = 3;
pub const FORMAT_FLOAT64: u32 = 4;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum StreamError {
    #[error("TCI binary frame shorter than its 64-byte header")]
    ShortHeader,
    #[error("unsupported TCI sample format {0}")]
    UnsupportedFormat(u32),
    #[error("TCI frame payload shorter than its declared length")]
    ShortPayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamHeader {
    pub receiver: u32,
    pub sample_rate: u32,
    pub format: u32,
    pub codec: u32,
    pub crc: u32,
    pub length: u32,
    /// `type` in the Python/wire naming.
    pub stream_type: u32,
}

impl StreamHeader {
    pub fn pack(&self) -> [u8; HEADER_SIZE] {
        let fields = [
            self.receiver,
            self.sample_rate,
            self.format,
            self.codec,
            self.crc,
            self.length,
            self.stream_type,
        ];
        let mut out = [0u8; HEADER_SIZE]; // reserved[9] stay zero
        for (i, v) in fields.into_iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        out
    }

    pub fn unpack(data: &[u8]) -> Result<Self, StreamError> {
        if data.len() < HEADER_SIZE {
            return Err(StreamError::ShortHeader);
        }
        let f = |i: usize| u32::from_le_bytes(data[i * 4..i * 4 + 4].try_into().expect("4 bytes"));
        Ok(Self {
            receiver: f(0),
            sample_rate: f(1),
            format: f(2),
            codec: f(3),
            crc: f(4),
            length: f(5),
            stream_type: f(6),
        })
    }
}

/// Decode `length` samples to f32 in -1..1 (flat, channels interleaved).
///
/// Bytes past `length` samples are ignored; a payload shorter than `length` samples is
/// [`StreamError::ShortPayload`] (numpy's `frombuffer(count=...)` raised `ValueError` there).
pub fn decode_samples(fmt: u32, payload: &[u8], length: usize) -> Result<Vec<f32>, StreamError> {
    let width = match fmt {
        FORMAT_INT16 => 2,
        FORMAT_INT24 => 3,
        FORMAT_INT32 | FORMAT_FLOAT32 => 4,
        FORMAT_FLOAT64 => 8,
        other => return Err(StreamError::UnsupportedFormat(other)),
    };
    let need = length.checked_mul(width).ok_or(StreamError::ShortPayload)?;
    let data = payload.get(..need).ok_or(StreamError::ShortPayload)?;
    let chunks = data.chunks_exact(width);
    let out = match fmt {
        FORMAT_FLOAT32 => chunks.map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect(),
        FORMAT_FLOAT64 => chunks
            .map(|b| f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f32)
            .collect(),
        FORMAT_INT16 => chunks.map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0).collect(),
        FORMAT_INT32 => chunks
            .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0)
            .collect(),
        // 24-bit little-endian two's complement: sign-extend through the top byte of an i32.
        _ => chunks.map(|b| (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0).collect(),
    };
    Ok(out)
}

/// Parse a binary frame -> (header, f32 samples interleaved).
pub fn decode_stream(frame: &[u8]) -> Result<(StreamHeader, Vec<f32>), StreamError> {
    let hdr = StreamHeader::unpack(frame)?;
    let samples = decode_samples(hdr.format, &frame[HEADER_SIZE..], hdr.length as usize)?;
    Ok((hdr, samples))
}

/// Build a TX audio frame (float32) from interleaved stereo samples.
/// (Python defaults: `sample_rate` 48000, `receiver` 0.)
pub fn encode_tx_audio(samples: &[f32], sample_rate: u32, receiver: u32) -> Vec<u8> {
    let hdr = StreamHeader {
        receiver,
        sample_rate,
        format: FORMAT_FLOAT32,
        codec: 0,
        crc: 0,
        length: u32::try_from(samples.len()).expect("TX audio frame too long"),
        stream_type: STREAM_TX_AUDIO,
    };
    let mut out = Vec::with_capacity(HEADER_SIZE + samples.len() * 4);
    out.extend_from_slice(&hdr.pack());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}
