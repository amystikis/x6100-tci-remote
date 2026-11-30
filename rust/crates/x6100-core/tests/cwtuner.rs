//! Port of tests/test_cwtuner.py (the non-GUI parts; the SpectrumView tests belong to the GUI crate).

use x6100_core::cwtuner::{
    analyze, smooth, target_hz, window_half_width, window_levels, CwTune, DEFAULT_JUMP_HZ, DEFAULT_SMOOTH_ALPHA,
};
use x6100_core::spectrum::SpectrumFrame;

const N: usize = 1024;
const SPAN: u32 = 100_000;
const CENTRE: u32 = 7_030_000;
const HZ_BIN: f64 = SPAN as f64 / N as f64;
const ALIGN_TOL: f64 = 20.0;

/// Deterministic standard normal noise (splitmix64 + Box-Muller) standing in for numpy's default_rng.
struct Noise(u64);

impl Noise {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn uniform(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }

    fn normal(&mut self) -> f64 {
        let (u1, u2) = (self.uniform(), self.uniform());
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

/// Frame with Gaussian-ish peaks at given offsets (Hz from the centre) and heights (raw units).
fn frame_with_seed(peaks: &[(f64, f64)], seed: u64) -> SpectrumFrame {
    let mut rng = Noise(seed);
    let bins = (0..N)
        .map(|x| {
            let mut v = 140.0 + rng.normal();
            for &(off, h) in peaks {
                let d = (x as f64 - (N as f64 / 2.0 + off / HZ_BIN)) / 1.2;
                v += h * (-(d * d)).exp();
            }
            v.clamp(0.0, 255.0) as u8
        })
        .collect();
    SpectrumFrame::new(CENTRE, SPAN, 1, bins)
}

fn frame_with(peaks: &[(f64, f64)]) -> SpectrumFrame {
    frame_with_seed(peaks, 1)
}

fn sm(prev: Option<&CwTune>, new: Option<CwTune>, bw: f64) -> Option<CwTune> {
    smooth(prev, new, bw, DEFAULT_SMOOTH_ALPHA, DEFAULT_JUMP_HZ)
}

#[test]
fn offset_estimate_follows_the_peak() {
    for off in [-250.0, -120.0, 0.0, 48.0, 100.0, 233.0] {
        let t = analyze(&frame_with(&[(off, 50.0)]), 500.0, None, 0.0).expect("signal");
        assert!((t.offset_hz - off).abs() < 30.0, "{off} {}", t.offset_hz); // within a third of a ~98 Hz bin
    }
}

#[test]
fn alignment_and_passband_flags() {
    let on = analyze(&frame_with(&[(3.0, 60.0)]), 500.0, None, 0.0).unwrap();
    assert!(on.aligned && on.in_passband);
    let near = analyze(&frame_with(&[(150.0, 60.0)]), 500.0, None, 0.0).unwrap();
    assert!(!near.aligned && near.in_passband);
    let far = analyze(&frame_with(&[(380.0, 60.0)]), 200.0, Some(500.0), 0.0); // outside +-100 Hz
    assert!(far.is_some_and(|f| !f.in_passband));
}

#[test]
fn no_signal_returns_none() {
    assert!(analyze(&frame_with(&[]), 500.0, None, 0.0).is_none());
    assert!(analyze(&frame_with(&[(0.0, 4.0)]), 500.0, None, 0.0).is_none()); // a bump below the threshold
}

#[test]
fn ignores_signals_outside_the_window() {
    assert!(analyze(&frame_with(&[(5_000.0, 80.0)]), 500.0, None, 0.0).is_none());
}

#[test]
fn window_levels_and_half_width() {
    let f = frame_with(&[(0.0, 60.0)]);
    let lv = window_levels(&f, 400.0, 21, None, 0.0);
    assert_eq!(lv.len(), 21);
    let argmax = lv
        .iter()
        .enumerate()
        .fold(0, |b, (i, &v)| if v > lv[b] { i } else { b });
    let (mx, mn) = (
        lv.iter().cloned().fold(f64::MIN, f64::max),
        lv.iter().cloned().fold(f64::MAX, f64::min),
    );
    assert!([9, 10, 11].contains(&argmax) && mx > mn + 30.0, "{argmax} {mx} {mn}");
    assert_eq!(window_half_width(500.0), 400.0);
    assert_eq!(window_half_width(100.0), 300.0);
    // explicit per-bin values are used instead of the raw bins
    let ones = vec![1.0; N];
    assert!(window_levels(&f, 400.0, 8, Some(&ones), 0.0).iter().all(|&v| v == 1.0));
}

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len() as f64
}

fn std(v: &[f64]) -> f64 {
    let m = mean(v);
    (v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / v.len() as f64).sqrt()
}

#[test]
fn smoothing_reduces_jitter_and_restarts_on_a_new_station() {
    let mut seeds = Noise(3);
    let (mut raw, mut smoothed, mut prev) = (Vec::new(), Vec::new(), None::<CwTune>);
    for _ in 0..200 {
        let t = analyze(
            &frame_with_seed(&[(70.0, 34.0)], seeds.next_u64() >> 34),
            700.0,
            None,
            0.0,
        )
        .unwrap();
        raw.push(t.offset_hz);
        prev = sm(prev.as_ref(), Some(t), 700.0);
        smoothed.push(prev.unwrap().offset_hz);
    }
    assert!(
        std(&smoothed[20..]) < 0.6 * std(&raw[20..]),
        "{} {}",
        std(&smoothed[20..]),
        std(&raw[20..])
    );
    assert!((mean(&smoothed[20..]) - 70.0).abs() < 8.0);
    let a = CwTune::new(70.0, 30.0, true, false);
    // another station: no blending
    assert_eq!(
        sm(Some(&a), Some(CwTune::new(-300.0, 30.0, true, false)), 700.0)
            .unwrap()
            .offset_hz,
        -300.0
    );
    assert!(sm(Some(&a), None, 700.0).is_none());
    assert_eq!(sm(None, Some(a), 700.0), Some(a));
}

#[test]
fn signal_at_the_cw_pitch_is_on_tone_and_cwr_mirrors() {
    assert_eq!(target_hz("cw", 600.0), 600.0);
    assert_eq!(target_hz("cwr", 600.0), -600.0);
    let t = analyze(&frame_with(&[(600.0, 60.0)]), 500.0, None, 600.0).unwrap();
    assert!(t.aligned && t.offset_hz.abs() < ALIGN_TOL);
    let t = analyze(&frame_with(&[(-600.0, 60.0)]), 500.0, None, -600.0).unwrap();
    assert!(t.aligned);
    let off = analyze(&frame_with(&[(650.0, 60.0)]), 500.0, None, 600.0).unwrap();
    assert!(20.0 < off.offset_hz && off.offset_hz < 80.0 && !off.aligned); // 50 Hz high of the tone
                                                                           // a signal on the VFO line is NOT on tone any more when the pitch is 600
    let on_line = analyze(&frame_with(&[(0.0, 60.0)]), 500.0, None, 600.0);
    assert!(on_line.is_none_or(|t| !t.aligned));
}

#[test]
fn pitch_comes_from_the_radio_kt_not_a_fixed_700() {
    use x6100_core::panelinfo::{PanelInfo, DEFAULT_CW_PITCH};
    let mut info = PanelInfo::default();
    assert_eq!(info.cw_pitch(), DEFAULT_CW_PITCH);
    info.apply(r#"state {"kt":550}"#);
    assert_eq!(info.cw_pitch(), 550);
    let t = analyze(
        &frame_with(&[(550.0, 60.0)]),
        500.0,
        None,
        target_hz("cw", info.cw_pitch() as f64),
    )
    .unwrap();
    assert!(t.aligned);
    info.apply(r#"state {"kt":5000}"#); // out of range: default
    assert_eq!(info.cw_pitch(), 700);
}
