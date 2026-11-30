//! CW tuning aid: where is the strongest signal relative to the CW pitch from the VFO line. Port of
//! `cwtuner.py`. Owner: C.
//!
//! The target is always [`target_hz`]`(mode, pitch)` where `pitch` is the radio's `kt`
//! (`PanelInfo::cw_pitch()`), never a hard-coded 700.

use crate::spectrum::SpectrumFrame;

pub const MIN_STRENGTH: f64 = 10.0;
pub const ALIGNED_HZ: f64 = 20.0;
pub const SMOOTH_ALPHA: f64 = 0.1;
pub const HOLD_S: f64 = 2.0;
pub const SHOWN_EVERY_S: f64 = 0.3;
pub const BAR_FALL_PER_S: f64 = 0.5;
/// Defaults of `smooth()` in Python.
pub const DEFAULT_SMOOTH_ALPHA: f64 = 0.25;
pub const DEFAULT_JUMP_HZ: f64 = 150.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CwTune {
    /// peak minus target (positive: above)
    pub offset_hz: f64,
    /// peak minus the window median (raw units)
    pub strength: f64,
    pub in_passband: bool,
    /// |offset| <= ALIGNED_HZ
    pub aligned: bool,
}

impl CwTune {
    pub fn new(offset_hz: f64, strength: f64, in_passband: bool, aligned: bool) -> Self {
        CwTune {
            offset_hz,
            strength,
            in_passband,
            aligned,
        }
    }
}

/// numpy `interp(x, arange(len(fp)), fp)`: linear interpolation over unit-spaced points, clamped at the ends.
fn interp_unit(x: f64, fp: &[f64]) -> f64 {
    let n = fp.len();
    if n == 0 {
        return f64::NAN;
    }
    if x.is_nan() {
        return f64::NAN;
    }
    if x <= 0.0 {
        return fp[0];
    }
    let last = (n - 1) as f64;
    if x >= last {
        return fp[n - 1];
    }
    let i = x.floor() as usize;
    let t = x - i as f64;
    if t == 0.0 {
        return fp[i];
    }
    fp[i] + (fp[i + 1] - fp[i]) * t
}

/// `n` values sampled evenly over centre +- `half_window_hz` (linear interpolation, numpy `interp` semantics:
/// clamped at the ends). Uses the raw bins unless `values` (one per bin) is given.
pub fn window_levels(
    frame: &SpectrumFrame,
    half_window_hz: f64,
    n: usize,
    values: Option<&[f64]>,
    centre_hz: f64,
) -> Vec<f64> {
    let nb = frame.bins.len();
    let centre_idx = nb as f64 / 2.0;
    let raw: Vec<f64>;
    let src: &[f64] = match values {
        Some(v) => v,
        None => {
            raw = frame.bins.iter().map(|&b| f64::from(b)).collect();
            &raw
        }
    };
    let hz_bin = frame.hz_per_bin();
    // np.linspace(-h, h, n, endpoint=False) + h / n
    let step = if n == 0 { 0.0 } else { 2.0 * half_window_hz / n as f64 };
    (0..n)
        .map(|k| {
            let offset = -half_window_hz + k as f64 * step + half_window_hz / n as f64;
            interp_unit(centre_idx + (centre_hz + offset) / hz_bin, src)
        })
        .collect()
}

/// +pitch in CW, -pitch in CW-R ("cwr").
pub fn target_hz(mode: &str, pitch_hz: f64) -> f64 {
    if mode == "cwr" {
        -pitch_hz
    } else {
        pitch_hz
    }
}

/// numpy `median` of a non-empty slice.
fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let m = v.len() / 2;
    if v.len() % 2 == 1 {
        v[m]
    } else {
        (v[m - 1] + v[m]) / 2.0
    }
}

/// Strongest peak around `target_hz` (relative to the VFO), parabolic interpolation; `None` if nothing stands
/// out. `half_window_hz` defaults to `window_half_width(bandwidth_hz)`.
pub fn analyze(
    frame: &SpectrumFrame,
    bandwidth_hz: f64,
    half_window_hz: Option<f64>,
    target_hz: f64,
) -> Option<CwTune> {
    let half = half_window_hz.unwrap_or_else(|| window_half_width(bandwidth_hz));
    let nb = frame.bins.len();
    if nb < 8 || frame.span_hz == 0 {
        return None;
    }
    let hz_bin = frame.hz_per_bin();
    let vfo = nb as f64 / 2.0;
    let centre = vfo + target_hz / hz_bin;
    let lo_f = (centre - half / hz_bin).floor();
    let hi_f = (centre + half / hz_bin).ceil();
    if !lo_f.is_finite() || !hi_f.is_finite() {
        return None;
    }
    let lo = lo_f.max(1.0) as i64;
    let hi = hi_f.min((nb - 2) as f64) as i64;
    if hi < lo {
        return None;
    }
    let (lo, hi) = (lo as usize, hi as usize);
    let seg: Vec<f64> = frame.bins[lo..=hi].iter().map(|&b| f64::from(b)).collect();
    // np.argmax: the first maximum
    let mut k = 0;
    for (j, &v) in seg.iter().enumerate() {
        if v > seg[k] {
            k = j;
        }
    }
    let i = lo + k;
    let strength = seg[k] - median(&seg);
    if strength < MIN_STRENGTH {
        return None;
    }
    let (y0, y1, y2) = (
        f64::from(frame.bins[i - 1]),
        f64::from(frame.bins[i]),
        f64::from(frame.bins[i + 1]),
    );
    let denom = y0 - 2.0 * y1 + y2;
    let delta = if denom == 0.0 {
        0.0
    } else {
        (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5)
    };
    let offset = (i as f64 + delta - centre) * hz_bin;
    Some(CwTune::new(
        offset,
        strength,
        offset.abs() <= bandwidth_hz / 2.0,
        offset.abs() <= ALIGNED_HZ,
    ))
}

/// max(bandwidth * 0.8, 300).
pub fn window_half_width(bandwidth_hz: f64) -> f64 {
    (bandwidth_hz * 0.8).max(300.0)
}

/// Exponential smoothing; restarts on a new signal or a jump of more than `jump_hz`.
pub fn smooth(
    prev: Option<&CwTune>,
    new: Option<CwTune>,
    bandwidth_hz: f64,
    alpha: f64,
    jump_hz: f64,
) -> Option<CwTune> {
    let (Some(prev), Some(new)) = (prev, new) else {
        return new;
    };
    if (new.offset_hz - prev.offset_hz).abs() > jump_hz {
        return Some(new);
    }
    let off = prev.offset_hz + alpha * (new.offset_hz - prev.offset_hz);
    Some(CwTune::new(
        off,
        new.strength,
        off.abs() <= bandwidth_hz / 2.0,
        off.abs() <= ALIGNED_HZ,
    ))
}
