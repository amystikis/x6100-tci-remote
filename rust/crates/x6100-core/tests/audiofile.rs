//! Port of tests/test_audiofile.py.

use chrono::{TimeZone, Utc};
use x6100_core::audiofile::{
    read_audio, recording_name, to_tx_stereo, unique_path, AudioData, AudioFileError, FilePlayer, WavRecorder, TX_RATE,
};
use x6100_core::tci::client::TxSource;

fn tone(rate: u32, secs: f64, hz: f64) -> Vec<f32> {
    (0..(rate as f64 * secs) as usize)
        .map(|i| (0.5 * (2.0 * std::f64::consts::PI * hz * i as f64 / rate as f64).sin()) as f32)
        .collect()
}

fn max_abs(v: impl IntoIterator<Item = f32>) -> f32 {
    v.into_iter().fold(0.0, |m, x| m.max(x.abs()))
}

#[test]
fn recording_name_has_utc_time_frequency_and_mode() {
    let n = recording_name(
        7_151_000,
        "lsb",
        Some(Utc.with_ymd_and_hms(2026, 11, 26, 11, 45, 30).unwrap()),
    );
    assert_eq!(n, "x6100_20261126_114530Z_7151.000kHz_LSB.wav");
    assert!(recording_name(14_074_000, "", None).ends_with("_14074.000kHz_UNKNOWN.wav"));
}

#[test]
fn unique_path_does_not_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(unique_path(dir.path(), "a.wav").file_name().unwrap(), "a.wav");
    std::fs::write(dir.path().join("a.wav"), b"x").unwrap();
    assert_eq!(unique_path(dir.path(), "a.wav").file_name().unwrap(), "a_2.wav");
    std::fs::write(dir.path().join("a_2.wav"), b"x").unwrap();
    assert_eq!(unique_path(dir.path(), "a.wav").file_name().unwrap(), "a_3.wav");
}

#[test]
fn recorder_writes_a_readable_16_bit_stereo_wav() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("sub").join("r.wav"); // parent directories are created
    let mut rec = WavRecorder::new(&p, 48000, 2).unwrap();
    let mono = tone(48000, 0.5, 1000.0);
    let stereo: Vec<f32> = mono.iter().flat_map(|&x| [x, x]).collect();
    for chunk in stereo.chunks(2048 * 2) {
        rec.write(chunk).unwrap();
    }
    rec.close().unwrap();
    rec.close().unwrap(); // idempotent
    assert_eq!(rec.frames(), mono.len() as u64);
    assert!((rec.seconds() - 0.5).abs() < 1e-6);
    let r = hound::WavReader::open(&p).unwrap();
    let spec = r.spec();
    assert_eq!(
        (spec.channels, spec.bits_per_sample, spec.sample_rate, r.duration()),
        (2, 16, 48000, mono.len() as u32)
    );
    let data = read_audio(&p).unwrap();
    assert_eq!((data.rate, data.channels, data.frames()), (48000, 2, mono.len()));
    let left = data.channel(0);
    assert!(max_abs(left.iter().zip(&mono).map(|(a, b)| a - b)) < 1e-3); // 16-bit quantisation only
}

#[test]
fn recorder_drops_a_partial_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut rec = WavRecorder::new(&dir.path().join("p.wav"), 48000, 2).unwrap();
    rec.write(&[0.1, 0.2, 0.3]).unwrap();
    assert_eq!(rec.frames(), 1);
}

#[test]
fn recorder_clips_instead_of_wrapping() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("c.wav");
    let mut rec = WavRecorder::new(&p, 48000, 2).unwrap();
    rec.write(&[3.0, -3.0, 0.0, 0.0]).unwrap();
    rec.close().unwrap();
    let data = read_audio(&p).unwrap();
    assert!(data.samples[0] > 0.99 && data.samples[1] < -0.99);
}

fn write_wav(path: &std::path::Path, tag: u16, bits: u16, rate: u32, samples: &[u8], channels: u16, extensible: bool) {
    let block = channels * bits / 8;
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&(if extensible { 0xFFFE } else { tag }).to_le_bytes());
    fmt.extend_from_slice(&channels.to_le_bytes());
    fmt.extend_from_slice(&rate.to_le_bytes());
    fmt.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
    fmt.extend_from_slice(&block.to_le_bytes());
    fmt.extend_from_slice(&bits.to_le_bytes());
    if extensible {
        fmt.extend_from_slice(&22u16.to_le_bytes());
        fmt.extend_from_slice(&bits.to_le_bytes());
        fmt.extend_from_slice(&0u32.to_le_bytes());
        fmt.extend_from_slice(&tag.to_le_bytes());
        fmt.extend_from_slice(b"\x00\x00\x00\x00\x10\x00\x80\x00\x00\xaa\x00\x38\x9b\x71");
    }
    let mut body = b"WAVEfmt ".to_vec();
    body.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
    body.extend_from_slice(&fmt);
    body.extend_from_slice(b"data");
    body.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&((body.len() + samples.len()) as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out.extend_from_slice(samples);
    std::fs::write(path, out).unwrap();
}

#[test]
fn read_audio_formats() {
    let dir = tempfile::tempdir().unwrap();
    let x = [0.0f32, 0.5, -0.5, 0.25];
    let cases: Vec<(&str, u16, u16, Vec<u8>)> = vec![
        ("pcm8", 1, 8, x.iter().map(|v| (v * 127.0 + 128.0) as u8).collect()),
        (
            "pcm16",
            1,
            16,
            x.iter().flat_map(|v| ((v * 32767.0) as i16).to_le_bytes()).collect(),
        ),
        (
            "pcm32",
            1,
            32,
            x.iter()
                .flat_map(|v| ((*v as f64 * 2147483647.0) as i32).to_le_bytes())
                .collect(),
        ),
        ("f32", 3, 32, x.iter().flat_map(|v| v.to_le_bytes()).collect()),
        (
            "f64",
            3,
            64,
            x.iter().flat_map(|v| f64::from(*v).to_le_bytes()).collect(),
        ),
    ];
    for (name, tag, bits, raw) in cases {
        let p = dir.path().join(format!("{name}.wav"));
        write_wav(&p, tag, bits, 8000, &raw, 1, false);
        let data = read_audio(&p).unwrap();
        assert_eq!((data.rate, data.frames(), data.channels), (8000, 4, 1), "{name}");
        assert!(
            max_abs(data.samples.iter().zip(&x).map(|(a, b)| a - b)) < 0.02,
            "{name}"
        );
    }
    let b24: Vec<u8> = x
        .iter()
        .flat_map(|v| (((*v as f64) * 8388607.0) as i32).to_le_bytes()[..3].to_vec())
        .collect();
    write_wav(&dir.path().join("pcm24.wav"), 1, 24, 8000, &b24, 1, false);
    let d = read_audio(&dir.path().join("pcm24.wav")).unwrap();
    assert!(max_abs(d.samples.iter().zip(&x).map(|(a, b)| a - b)) < 1e-3);
    let f32s: Vec<u8> = x.iter().flat_map(|v| v.to_le_bytes()).collect();
    write_wav(&dir.path().join("ext.wav"), 3, 32, 8000, &f32s, 1, true);
    let d = read_audio(&dir.path().join("ext.wav")).unwrap();
    assert!(max_abs(d.samples.iter().zip(&x).map(|(a, b)| a - b)) < 1e-6);
}

#[test]
fn read_audio_rejects_junk() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.wav"), b"not a wav at all").unwrap();
    match read_audio(&dir.path().join("a.wav")) {
        Err(AudioFileError::Format(m)) => assert_eq!(m, "not a WAV file"),
        other => panic!("{other:?}"),
    }
    write_wav(&dir.path().join("adpcm.wav"), 2, 4, 8000, &[0; 8], 1, false);
    match read_audio(&dir.path().join("adpcm.wav")) {
        Err(AudioFileError::Format(m)) => assert_eq!(m, "unsupported WAV format (tag 2, 4 bit); use 16-bit PCM"),
        other => panic!("{other:?}"),
    }
    write_wav(&dir.path().join("empty.wav"), 1, 16, 8000, &[], 1, false);
    assert!(
        matches!(read_audio(&dir.path().join("empty.wav")), Err(AudioFileError::Format(m)) if m == "WAV file is empty")
    );
}

#[test]
fn to_tx_stereo_resamples_and_mixes_down() {
    let t = tone(8000, 1.0, 440.0);
    let st: Vec<f32> = t.iter().flat_map(|&x| [x, -x]).collect();
    let out = to_tx_stereo(
        &AudioData {
            samples: st,
            channels: 2,
            rate: 8000,
        },
        TX_RATE,
    );
    assert_eq!(out.len(), 48000 * 2);
    assert!(max_abs(out.iter().copied()) < 1e-4); // opposite channels cancel in the mono mix
    let hi = to_tx_stereo(
        &AudioData {
            samples: tone(96000, 1.0, 1000.0),
            channels: 1,
            rate: 96000,
        },
        TX_RATE,
    );
    assert_eq!(hi.len(), 48000 * 2);
    let m = max_abs(hi.iter().copied());
    assert!(0.4 < m && m < 0.55, "{m}");
    assert!(hi.as_chunks::<2>().0.iter().all(|f| f[0] == f[1]));
}

#[test]
fn player_blocks_gain_tail_and_done() {
    let p = FilePlayer::new(
        &AudioData {
            samples: tone(48000, 0.1, 1000.0),
            channels: 1,
            rate: 48000,
        },
        0.5,
        TX_RATE,
    );
    assert_eq!(p.total(), 4800);
    assert!((p.seconds() - 0.1).abs() < 1e-9 && !p.done());
    let first = p.read_frames(2048);
    assert_eq!(first.len(), 2048 * 2);
    assert!(max_abs(first) <= 0.26); // 0.5 amplitude x 0.5 gain
    assert!((p.position_s() - 2048.0 / 48000.0).abs() < 1e-9);
    p.set_gain(1.0);
    assert_eq!(p.gain(), 1.0);
    let mut seen = 2048;
    while !p.done() {
        assert_eq!(p.read_frames(2048).len(), 2048 * 2);
        seen += 2048;
    }
    assert!(seen >= p.total() + p.tail());
    assert!((p.position_s() - 0.1).abs() < 1e-9);
    assert_eq!(max_abs(p.read_frames(2048)), 0.0); // silence after the end
}
