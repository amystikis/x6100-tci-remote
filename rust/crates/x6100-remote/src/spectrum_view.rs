//! Spectrum trace + band plan + DX spots + CW tuner (canvas) above a scrolling waterfall (image). Port of
//! `gui/spectrum_view.py`. Owner: E.
//!
//! Rendering model (iced):
//! * [`SpectrumView`] is plain state owned by the App; `push(frame)` updates levels, the CW tuner reading and the
//!   waterfall buffer, then clears the canvas `Cache` (invalidated per frame).
//! * The trace, axis, band-plan strip, spot lanes, passband/VFO markers and CW tuner meter are drawn by
//!   [`SpectrumCanvas`] (a `canvas::Program` borrowing the view) through `cache.draw(..)`.
//! * The waterfall is an RGBA buffer (`rows x nbins x 4`) that scrolls one row per frame (and shifts sideways
//!   when the VFO moves); after each push a new `image::Handle::from_rgba` is built from it (cropped to the
//!   display zoom) and drawn into the canvas below the band-plan strip.
//! * While transmitting the radio sends no spectrum: the view dims and keeps scrolling empty rows on a 70 ms
//!   tick (`tx_row`, driven by the App's subscription).
//! * CW tuner target is `cwtuner::target_hz(mode, PanelInfo::cw_pitch())` passed in by the App, never 700.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Instant;

use iced::alignment::Vertical;
use iced::mouse;
use iced::widget::canvas::{self, Cache, Event, Frame, Geometry, LineDash, Path, Stroke};
use iced::widget::image;
use iced::widget::text::Alignment;
use iced::{Color, Font, Length, Point, Rectangle, Renderer, Size};
use x6100_core::cwtuner::{
    self, CwTune, BAR_FALL_PER_S, DEFAULT_JUMP_HZ, HOLD_S, SHOWN_EVERY_S, SMOOTH_ALPHA,
};
use x6100_core::panelinfo::{PlanSegment, Spot, PLAN_CW, PLAN_DIGITAL, PLAN_PHONE};
use x6100_core::spectrum::SpectrumFrame;

use crate::themes::hex;
use crate::widgets::{label, with_alpha, BOLD};

pub const AXIS_H: f32 = 18.0;
/// band-plan strip under the frequency axis (holds the labels)
pub const PLAN_H: f32 = 14.0;
pub const SPOT_LANES: usize = 3;
pub const SPOT_LANE_H: f32 = 13.0;
pub const PLAN_OTHER_COLOR: u32 = 0x64748b;
pub const PLAN_OTHER_LABELS: [&str; 2] = ["OTHER", "OTH"];
pub const TICK_STEPS: [u32; 11] = [
    500, 1000, 2000, 2500, 5000, 10_000, 20_000, 50_000, 100_000, 250_000, 500_000,
];
pub const DEFAULT_WATERFALL: &str = "Classic";
pub const DEFAULT_SPECTRUM: &str = "Green";
pub const DEFAULT_SPOTS: &str = "By mode";
pub const ZOOM_LEVELS: [u32; 4] = [1, 2, 4, 8];
pub const NF_MARGIN: f32 = 0.08;
pub const TRACE_MARGIN: f32 = 0.04;
pub const NF_MANUAL: f32 = 0.25;
pub const DEFAULT_ROWS: usize = 240;
/// TX scroll tick (about the radio's own frame rate).
pub const TX_ROW_MS: u64 = 70;
/// Height of the CW tuner bars.
pub const CW_BAR_H: f32 = 28.0;
/// Number of CW tuner bars.
pub const CW_BARS: usize = 21;

/// (kind, colour) for PLAN_CW / PLAN_DIGITAL / PLAN_PHONE; others use PLAN_OTHER_COLOR.
pub const PLAN_COLORS: [(i32, u32); 3] = [
    (PLAN_CW, 0x3b82f6),
    (PLAN_DIGITAL, 0xa855f7),
    (PLAN_PHONE, 0x22c55e),
];

/// Longest label that fits first: PLAN_CW ("CW"), PLAN_DIGITAL ("DIGITAL","DIGI","DG"), PLAN_PHONE (...).
pub fn plan_labels(kind: i32) -> &'static [&'static str] {
    match kind {
        PLAN_CW => &["CW"],
        PLAN_DIGITAL => &["DIGITAL", "DIGI", "DG"],
        PLAN_PHONE => &["ALL MODES / SSB", "ALL / SSB", "SSB", "PH"],
        _ => &PLAN_OTHER_LABELS,
    }
}

/// Band-plan colour of a segment kind.
pub fn plan_color(kind: i32) -> Color {
    hex(PLAN_COLORS
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, c)| *c)
        .unwrap_or(PLAN_OTHER_COLOR))
}

/// Spot call colour by mode: CW amber, SSB cyan, else default.
pub const SPOT_COLORS: [(&str, u32); 2] = [("CW", 0xf0a830), ("SSB", 0x4cc9f0)];
/// Spot colour of other modes.
pub const SPOT_OTHER_COLOR: u32 = 0xa0a8b8;
/// DX call-sign colour schemes (None: by mode).
pub const SPOT_SCHEMES: [(&str, Option<u32>); 7] = [
    ("By mode", None),
    ("Green", Some(0x3ddc97)),
    ("Red", Some(0xff5a5a)),
    ("Cyan", Some(0x4cc9f0)),
    ("Amber", Some(0xf0a830)),
    ("White", Some(0xe6edf7)),
    ("Magenta", Some(0xe879f9)),
];
/// 5 evenly spaced colour stops, weak -> strong.
pub const WATERFALL_SCHEMES: [(&str, [[u8; 3]; 5]); 6] = [
    (
        "Classic",
        [
            [2, 6, 28],
            [8, 48, 168],
            [0, 200, 210],
            [245, 225, 50],
            [255, 70, 30],
        ],
    ),
    (
        "Inferno",
        [
            [0, 0, 4],
            [87, 16, 110],
            [188, 55, 84],
            [249, 142, 9],
            [252, 255, 164],
        ],
    ),
    (
        "Viridis",
        [
            [68, 1, 84],
            [59, 82, 139],
            [33, 145, 140],
            [94, 201, 98],
            [253, 231, 37],
        ],
    ),
    (
        "Grayscale",
        [
            [0, 0, 0],
            [64, 64, 64],
            [128, 128, 128],
            [192, 192, 192],
            [255, 255, 255],
        ],
    ),
    (
        "Green phosphor",
        [
            [0, 8, 0],
            [0, 70, 10],
            [0, 150, 30],
            [80, 230, 60],
            [220, 255, 200],
        ],
    ),
    (
        "Ice",
        [
            [5, 10, 30],
            [20, 60, 120],
            [60, 140, 200],
            [170, 220, 245],
            [255, 255, 255],
        ],
    ),
];
/// Trace colours.
pub const SPECTRUM_SCHEMES: [(&str, u32); 6] = [
    ("Green", 0x3ddc97),
    ("Red", 0xff5a5a),
    ("Cyan", 0x4cc9f0),
    ("Amber", 0xf0a830),
    ("White", 0xe6edf7),
    ("Magenta", 0xe879f9),
];

/// Names of the waterfall schemes, in menu order.
pub fn waterfall_scheme_names() -> Vec<String> {
    WATERFALL_SCHEMES
        .iter()
        .map(|(n, _)| (*n).to_owned())
        .collect()
}

/// Names of the trace colour schemes, in menu order.
pub fn spectrum_scheme_names() -> Vec<String> {
    SPECTRUM_SCHEMES
        .iter()
        .map(|(n, _)| (*n).to_owned())
        .collect()
}

/// Names of the spot colour schemes, in menu order.
pub fn spot_scheme_names() -> Vec<String> {
    SPOT_SCHEMES.iter().map(|(n, _)| (*n).to_owned()).collect()
}

const SCOPE_BG: Color = hex(0x050a14);
const AMBER: Color = hex(0xf0a830);

/// 256-entry RGBA colour map for a waterfall scheme (unknown name: Classic).
pub fn make_lut(scheme: &str) -> [[u8; 4]; 256] {
    let stops = WATERFALL_SCHEMES
        .iter()
        .find(|(n, _)| *n == scheme)
        .or_else(|| {
            WATERFALL_SCHEMES
                .iter()
                .find(|(n, _)| *n == DEFAULT_WATERFALL)
        })
        .map(|(_, s)| *s)
        .unwrap_or(WATERFALL_SCHEMES[0].1);
    let mut lut = [[0u8, 0, 0, 255]; 256];
    for (i, entry) in lut.iter_mut().enumerate() {
        // np.interp(linspace(0, 1, 256), linspace(0, 1, 5), stop) then astype(uint32) (truncation)
        let x = i as f64 / 255.0 * 4.0;
        let k = (x.floor() as usize).min(3);
        let t = x - k as f64;
        for c in 0..3 {
            let (a, b) = (f64::from(stops[k][c]), f64::from(stops[k + 1][c]));
            entry[c] = (a + (b - a) * t) as u8;
        }
    }
    lut
}

/// First TICK_STEPS entry giving at most `target_ticks` ticks over the span.
pub fn nice_step(span_hz: f64, target_ticks: u32) -> u32 {
    TICK_STEPS
        .iter()
        .copied()
        .find(|&s| span_hz / f64::from(s) <= f64::from(target_ticks))
        .unwrap_or(TICK_STEPS[TICK_STEPS.len() - 1])
}

/// numpy `percentile` (linear method) of already sorted values.
fn percentile_sorted(sorted: &[f32], q: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = q / 100.0 * (sorted.len() - 1) as f32;
    let i = pos.floor() as usize;
    let t = pos - i as f32;
    match sorted.get(i + 1) {
        Some(&next) => sorted[i] + (next - sorted[i]) * t,
        None => sorted[i],
    }
}

/// numpy `median`.
fn median(values: &[f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut v = values.to_vec();
    v.sort_by(f32::total_cmp);
    let m = v.len() / 2;
    if v.len() % 2 == 1 {
        v[m]
    } else {
        (v[m - 1] + v[m]) / 2.0
    }
}

/// Approximate advance width of `s` at `size` px (no text measuring in a canvas; caps and digits ~0.62 em).
pub fn text_width(s: &str, size: f32) -> f32 {
    s.chars().count() as f32 * size * 0.62
}

fn hz_per_bin(f: &SpectrumFrame) -> f64 {
    f64::from(f.span_hz) / f.bins.len().max(1) as f64
}

/// Auto-scaling of the radio's uncalibrated bin values to 0..1 (5th / 99.5th percentile, smoothed).
#[derive(Debug, Clone)]
pub struct Leveler {
    pub alpha: f32,
    pub lo: Option<f32>,
    pub hi: Option<f32>,
}

impl Leveler {
    pub fn new(alpha: f32) -> Self {
        Self {
            alpha,
            lo: None,
            hi: None,
        }
    }

    pub fn update(&mut self, bins: &[u8]) -> Vec<f32> {
        let mut sorted: Vec<f32> = bins.iter().map(|&b| f32::from(b)).collect();
        sorted.sort_by(f32::total_cmp);
        let lo = percentile_sorted(&sorted, 5.0) - 4.0;
        let hi = (percentile_sorted(&sorted, 99.5) + 4.0).max(lo + 40.0);
        let (lo, hi) = match (self.lo, self.hi) {
            (Some(l), Some(h)) => (l + self.alpha * (lo - l), h + self.alpha * (hi - h)),
            _ => (lo, hi),
        };
        self.lo = Some(lo);
        self.hi = Some(hi);
        bins.iter()
            .map(|&b| ((f32::from(b) - lo) / (hi - lo)).clamp(0.0, 1.0))
            .collect()
    }
}

impl Default for Leveler {
    fn default() -> Self {
        Self::new(0.08)
    }
}

/// Events of the spectrum view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpectrumEvent {
    /// absolute Hz that was clicked
    TuneTo(i64),
    /// +1 / -1 for a wheel notch
    Step(i32),
}

/// Spectrum + waterfall state.
#[derive(Debug)]
pub struct SpectrumView {
    rows: usize,
    frame: Option<Arc<SpectrumFrame>>,
    level: Option<Vec<f32>>,
    leveler: Leveler,
    lut: [[u8; 4]; 256],
    /// rows x nbins RGBA, newest row first
    waterfall_rgba: Vec<u8>,
    /// rows x nbins levels 0..255 (to recolour when the scheme changes)
    waterfall_levels: Vec<u8>,
    waterfall_median: Vec<f32>,
    waterfall: Option<image::Handle>,
    nf_auto: bool,
    nf_offset: f32,
    nf_contrast: f32,
    tr_auto: bool,
    tr_offset: f32,
    tr_med: f32,
    zoom: u32,
    spot_color: Option<Color>,
    trace_color: Color,
    passband: Option<(i64, i64)>,
    message: String,
    plan: Vec<PlanSegment>,
    spots: Vec<Spot>,
    pub show_spots: bool,
    pub show_cw_tuner: bool,
    cw_bw: Option<i64>,
    cw_target: f64,
    cw_tune: Option<CwTune>,
    cw_seen: Option<Instant>,
    cw_shown: Option<CwTune>,
    cw_shown_t: Option<Instant>,
    cw_hold: Vec<f32>,
    cw_hold_t: Option<Instant>,
    /// spot label boxes from the last draw, for hit testing
    spot_boxes: RefCell<Vec<(Rectangle, Spot)>>,
    transmitting: bool,
    pub frames: u64,
    cache: Cache,
}

impl SpectrumView {
    pub fn new(rows: usize) -> Self {
        let lut = make_lut(DEFAULT_WATERFALL);
        Self {
            rows: rows.max(1),
            frame: None,
            level: None,
            leveler: Leveler::default(),
            lut,
            waterfall_rgba: Vec::new(),
            waterfall_levels: Vec::new(),
            waterfall_median: Vec::new(),
            waterfall: None,
            nf_auto: true,
            nf_offset: 0.0,
            nf_contrast: 1.0,
            tr_auto: true,
            tr_offset: 0.0,
            tr_med: 0.0,
            zoom: 1,
            spot_color: None,
            trace_color: hex(0x3ddc97),
            passband: None,
            message: "No spectrum".to_owned(),
            plan: Vec::new(),
            spots: Vec::new(),
            show_spots: true,
            show_cw_tuner: true,
            cw_bw: None,
            cw_target: 0.0,
            cw_tune: None,
            cw_seen: None,
            cw_shown: None,
            cw_shown_t: None,
            cw_hold: Vec::new(),
            cw_hold_t: None,
            spot_boxes: RefCell::new(Vec::new()),
            transmitting: false,
            frames: 0,
            cache: Cache::new(),
        }
    }

    fn redraw(&self) {
        self.cache.clear();
    }

    #[allow(dead_code)] // accessor (tests, future use)
    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn set_message(&mut self, text: &str) {
        self.message = text.to_owned();
        if self.frame.is_none() {
            self.redraw();
        }
    }

    /// Passband relative to the VFO (Hz).
    pub fn set_passband(&mut self, lo: i64, hi: i64) {
        self.passband = Some((lo, hi));
        self.redraw();
    }

    #[allow(dead_code)] // accessor (tests, future use)
    pub fn passband(&self) -> Option<(i64, i64)> {
        self.passband
    }

    pub fn set_plan(&mut self, plan: Vec<PlanSegment>) {
        self.plan = plan;
        self.redraw();
    }

    pub fn set_spots(&mut self, spots: Vec<Spot>) {
        self.spots = spots;
        self.redraw();
    }

    /// `bandwidth_hz` Some while in CW/CW-R; `target_hz` from `cwtuner::target_hz(mode, info.cw_pitch())`.
    pub fn set_cw_tuner(&mut self, bandwidth_hz: Option<i64>, target_hz: f64) {
        self.cw_bw = bandwidth_hz;
        self.cw_target = target_hz;
        self.cw_tune = match (bandwidth_hz, &self.frame) {
            (Some(bw), Some(f)) if bw != 0 => cwtuner::analyze(f, bw as f64, None, target_hz),
            _ => None,
        };
        self.cw_seen = Some(Instant::now());
        self.cw_shown = self.cw_tune;
        self.cw_hold.clear();
        self.update_cw_bars();
        self.redraw();
    }

    /// The CW tuner settings: (bandwidth, target Hz from the VFO).
    #[allow(dead_code)] // accessor (tests, future use)
    pub fn cw_tuner(&self) -> (Option<i64>, f64) {
        (self.cw_bw, self.cw_target)
    }

    #[allow(dead_code)] // accessor (tests, future use)
    pub fn zoom(&self) -> u32 {
        self.zoom
    }

    pub fn set_zoom(&mut self, zoom: u32) {
        self.zoom = if ZOOM_LEVELS.contains(&zoom) { zoom } else { 1 };
        self.rebuild_image();
        self.update_cw_bars();
        self.redraw();
    }

    pub fn set_noise_floor(&mut self, auto: bool, offset: f32, contrast: f32) {
        self.nf_auto = auto;
        self.nf_offset = offset;
        self.nf_contrast = contrast.max(0.25);
        self.reshade_all();
        self.redraw();
    }

    pub fn set_trace_floor(&mut self, auto: bool, offset: f32) {
        self.tr_auto = auto;
        self.tr_offset = offset;
        self.redraw();
    }

    pub fn set_waterfall_scheme(&mut self, name: &str) {
        self.lut = make_lut(name);
        self.reshade_all();
        self.redraw();
    }

    pub fn set_spot_scheme(&mut self, name: &str) {
        self.spot_color = SPOT_SCHEMES
            .iter()
            .find(|(n, _)| *n == name)
            .and_then(|(_, c)| c.map(hex));
        self.redraw();
    }

    pub fn set_spectrum_scheme(&mut self, name: &str) {
        let c = SPECTRUM_SCHEMES
            .iter()
            .find(|(n, _)| *n == name)
            .or_else(|| {
                SPECTRUM_SCHEMES
                    .iter()
                    .find(|(n, _)| *n == DEFAULT_SPECTRUM)
            })
            .map(|(_, c)| *c)
            .unwrap_or(0x3ddc97);
        self.trace_color = hex(c);
        self.redraw();
    }

    pub fn set_show_cw_tuner(&mut self, on: bool) {
        self.show_cw_tuner = on;
        self.redraw();
    }

    pub fn set_show_spots(&mut self, on: bool) {
        self.show_spots = on;
        if !on {
            self.spot_boxes.borrow_mut().clear();
        }
        self.redraw();
    }

    /// The spot whose label is at (x, y) in canvas coordinates (from the last draw).
    #[allow(dead_code)] // accessor (tests, future use)
    pub fn spot_at(&self, x: f32, y: f32) -> Option<Spot> {
        if !self.show_spots {
            return None;
        }
        hit_spot(&self.spot_boxes.borrow(), x, y)
    }

    pub fn is_transmitting(&self) -> bool {
        self.transmitting
    }

    pub fn set_transmitting(&mut self, on: bool) {
        if on != self.transmitting {
            self.transmitting = on;
            self.redraw();
        }
    }

    /// One empty (dimmed) waterfall row while transmitting; call every TX_ROW_MS.
    pub fn tx_row(&mut self) {
        if self.waterfall_levels.is_empty() {
            return;
        }
        let n = self.nbins();
        self.scroll_rows(n);
        let bg = self.lut[0];
        fill_rgba(&mut self.waterfall_rgba[..n * 4], bg);
        self.waterfall_levels[..n].fill(0);
        self.rebuild_image();
        self.redraw();
    }

    pub fn clear(&mut self) {
        self.frame = None;
        self.level = None;
        self.waterfall_rgba.clear();
        self.waterfall_levels.clear();
        self.waterfall_median.clear();
        self.waterfall = None;
        self.leveler = Leveler::default();
        self.spot_boxes.borrow_mut().clear();
        self.redraw();
    }

    /// New frame: level, CW tuner, waterfall row (shifted if the centre moved), invalidate the cache.
    pub fn push(&mut self, frame: Arc<SpectrumFrame>) {
        let n = frame.bins.len();
        if n == 0 {
            return;
        }
        if self.nbins() != n || self.waterfall_levels.is_empty() {
            let bg = self.lut[0];
            self.waterfall_rgba = bg.iter().copied().cycle().take(self.rows * n * 4).collect();
            self.waterfall_levels = vec![0; self.rows * n];
            self.waterfall_median = vec![0.0; self.rows];
        } else if let Some(old) = self.frame.clone() {
            if old.center_hz != frame.center_hz || old.span_hz != frame.span_hz {
                self.shift_waterfall(&old, &frame);
            }
        }
        let level = self.leveler.update(&frame.bins);
        let lv: Vec<u8> = level.iter().map(|&l| (l * 255.0) as u8).collect();
        let m = median(&level);
        let med = if self.frames > 0 {
            0.85 * self.waterfall_median[0] + 0.15 * m
        } else {
            m
        };
        self.scroll_rows(n);
        self.waterfall_median[0] = med;
        self.waterfall_levels[..n].copy_from_slice(&lv);
        let row = self.shade_row(&lv, med);
        self.waterfall_rgba[..n * 4].copy_from_slice(&row);
        self.tr_med = if self.frames == 0 {
            m
        } else {
            0.9 * self.tr_med + 0.1 * m
        };
        self.level = Some(level);
        self.frame = Some(frame.clone());
        self.track_cw(&frame);
        self.update_cw_bars();
        self.frames += 1;
        self.rebuild_image();
        self.redraw();
    }

    #[allow(dead_code)] // accessor (tests, future use)
    pub fn frame(&self) -> Option<&SpectrumFrame> {
        self.frame.as_deref()
    }

    /// The current CW tuner reading shown (for tests / status).
    #[allow(dead_code)] // accessor (tests, future use)
    pub fn cw_reading(&self) -> Option<CwTune> {
        self.cw_shown
    }

    /// The smoothed (held) CW tuner reading.
    #[allow(dead_code)] // accessor (tests, future use)
    pub fn cw_tune(&self) -> Option<CwTune> {
        self.cw_tune
    }

    /// RGBA pixels of waterfall row `i` (0 = newest).
    #[allow(dead_code)] // accessor (tests, future use)
    pub fn waterfall_row(&self, i: usize) -> Option<&[u8]> {
        let n = self.nbins();
        if n == 0 || i >= self.rows {
            return None;
        }
        Some(&self.waterfall_rgba[i * n * 4..(i + 1) * n * 4])
    }

    /// Colour of an empty waterfall pixel (the scheme's weakest colour).
    #[allow(dead_code)] // accessor (tests, future use)
    pub fn background(&self) -> [u8; 4] {
        self.lut[0]
    }

    /// Trace canvas stacked over/above the waterfall image.
    pub fn view(&self) -> iced::Element<'_, SpectrumEvent> {
        canvas::Canvas::new(SpectrumCanvas { view: self })
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    // ---- internals ---------------------------------------------------------------------------------------------

    fn nbins(&self) -> usize {
        if self.waterfall_levels.is_empty() {
            0
        } else {
            self.waterfall_levels.len() / self.rows
        }
    }

    /// Move every row one down (the last falls out); row 0 keeps its old content.
    fn scroll_rows(&mut self, n: usize) {
        let rows = self.rows;
        if rows > 1 {
            self.waterfall_rgba
                .copy_within(0..(rows - 1) * n * 4, n * 4);
            self.waterfall_levels.copy_within(0..(rows - 1) * n, n);
            self.waterfall_median.copy_within(0..rows - 1, 1);
        }
    }

    fn floor_of(&self, med: f32) -> f32 {
        let floor = if self.nf_auto {
            med + NF_MARGIN + self.nf_offset
        } else {
            NF_MANUAL + self.nf_offset
        };
        floor.clamp(0.0, 0.9)
    }

    /// Colours for one row of waterfall levels with the noise floor applied.
    fn shade_row(&self, levels: &[u8], med: f32) -> Vec<u8> {
        let floor = self.floor_of(med);
        let gamma = 1.0 / self.nf_contrast;
        let mut out = Vec::with_capacity(levels.len() * 4);
        for &l in levels {
            let x = f32::from(l) / 255.0;
            let y = ((x - floor) / (1.0 - floor)).clamp(0.0, 1.0).powf(gamma);
            out.extend_from_slice(&self.lut[(y * 255.0) as u8 as usize]);
        }
        out
    }

    fn reshade_all(&mut self) {
        let n = self.nbins();
        if n == 0 {
            return;
        }
        for r in 0..self.rows {
            let row = self.shade_row(
                &self.waterfall_levels[r * n..(r + 1) * n],
                self.waterfall_median[r],
            );
            self.waterfall_rgba[r * n * 4..(r + 1) * n * 4].copy_from_slice(&row);
        }
        self.rebuild_image();
    }

    /// The radio re-centres on the VFO: slide the history so signals stay where they are.
    fn shift_waterfall(&mut self, old: &SpectrumFrame, new: &SpectrumFrame) {
        let n = self.nbins();
        let d = ((f64::from(new.center_hz) - f64::from(old.center_hz)) / hz_per_bin(new)).round()
            as i64;
        let bg = self.lut[0];
        let clear_all = old.span_hz != new.span_hz || d.unsigned_abs() as usize >= n;
        for r in 0..self.rows {
            let lv = &mut self.waterfall_levels[r * n..(r + 1) * n];
            let px = &mut self.waterfall_rgba[r * n * 4..(r + 1) * n * 4];
            if clear_all {
                lv.fill(0);
                fill_rgba(px, bg);
            } else if d > 0 {
                let d = d as usize;
                lv.copy_within(d.., 0);
                lv[n - d..].fill(0);
                px.copy_within(d * 4.., 0);
                fill_rgba(&mut px[(n - d) * 4..], bg);
            } else if d < 0 {
                let d = (-d) as usize;
                lv.copy_within(..n - d, d);
                lv[..d].fill(0);
                px.copy_within(..(n - d) * 4, d * 4);
                fill_rgba(&mut px[..d * 4], bg);
            }
        }
    }

    /// The image of the waterfall, cropped to the middle 1/zoom.
    fn rebuild_image(&mut self) {
        let n = self.nbins();
        if n == 0 {
            self.waterfall = None;
            return;
        }
        let vis = (n / self.zoom as usize).max(1);
        let start = (n - vis) / 2;
        let pixels = if vis == n {
            self.waterfall_rgba.clone()
        } else {
            let mut out = Vec::with_capacity(self.rows * vis * 4);
            for r in 0..self.rows {
                let base = r * n * 4;
                out.extend_from_slice(
                    &self.waterfall_rgba[base + start * 4..base + (start + vis) * 4],
                );
            }
            out
        };
        self.waterfall = Some(image::Handle::from_rgba(
            vis as u32,
            self.rows as u32,
            pixels,
        ));
    }

    /// Steady CW tuner reading: heavy smoothing, and the last reading is held while keyed CW is between elements.
    fn track_cw(&mut self, frame: &SpectrumFrame) {
        let Some(bw) = self.cw_bw.filter(|&b| b != 0) else {
            self.cw_tune = None;
            self.cw_shown = None;
            return;
        };
        let now = Instant::now();
        let raw = cwtuner::analyze(frame, bw as f64, None, self.cw_target);
        if raw.is_some() {
            self.cw_tune = cwtuner::smooth(
                self.cw_tune.as_ref(),
                raw,
                bw as f64,
                SMOOTH_ALPHA,
                DEFAULT_JUMP_HZ,
            );
            self.cw_seen = Some(now);
        } else if self
            .cw_seen
            .is_none_or(|t| now.duration_since(t).as_secs_f64() > HOLD_S)
        {
            self.cw_tune = None;
        }
        let stale = self
            .cw_shown_t
            .is_none_or(|t| now.duration_since(t).as_secs_f64() >= SHOWN_EVERY_S);
        if stale || self.cw_tune.is_none() != self.cw_shown.is_none() {
            self.cw_shown = self.cw_tune;
            self.cw_shown_t = Some(now);
        }
    }

    /// Peak-hold bar heights of the CW tuner meter (jump up at once, fall slowly).
    fn update_cw_bars(&mut self) {
        let (Some(bw), true, Some(level), Some(f)) =
            (self.cw_bw, self.show_cw_tuner, &self.level, &self.frame)
        else {
            return;
        };
        let half = cwtuner::window_half_width(bw as f64)
            .min(f64::from(f.span_hz) / f64::from(self.zoom) / 2.0);
        let values: Vec<f64> = level.iter().map(|&l| f64::from(l)).collect();
        let levels: Vec<f32> =
            cwtuner::window_levels(f, half, CW_BARS, Some(&values), self.cw_target)
                .into_iter()
                .map(|l| l.clamp(0.0, 1.0) as f32)
                .collect();
        let now = Instant::now();
        if self.cw_hold.len() != levels.len() {
            self.cw_hold = levels;
        } else {
            let dt = self
                .cw_hold_t
                .map(|t| now.duration_since(t).as_secs_f64())
                .unwrap_or(0.0);
            let fall = (BAR_FALL_PER_S * dt.min(0.5)) as f32;
            for (h, l) in self.cw_hold.iter_mut().zip(levels) {
                *h = l.max(*h - fall);
            }
        }
        self.cw_hold_t = Some(now);
    }

    /// Peak-hold bar heights (for tests).
    #[allow(dead_code)] // accessor (tests, future use)
    pub fn cw_bars(&self) -> &[f32] {
        &self.cw_hold
    }

    fn trace_levels(&self, level: &[f32]) -> Vec<f32> {
        let floor = (if self.tr_auto {
            self.tr_med + TRACE_MARGIN
        } else {
            0.0
        }) + self.tr_offset;
        let floor = floor.clamp(0.0, 0.9);
        level
            .iter()
            .map(|&l| ((l - floor) / (1.0 - floor)).clamp(0.0, 1.0))
            .collect()
    }

    /// Height of the trace area.
    pub fn plot_h(h: f32) -> f32 {
        60.0_f32.max(((h - AXIS_H - PLAN_H) * 0.38).floor())
    }

    fn vspan(&self, f: &SpectrumFrame) -> f64 {
        f64::from(f.span_hz) / f64::from(self.zoom)
    }

    /// Frequency at canvas x.
    pub fn hz_at(&self, x: f32, w: f32) -> Option<f64> {
        let f = self.frame.as_ref()?;
        if w <= 0.0 {
            return None;
        }
        Some(f64::from(f.center_hz) + (f64::from(x) / f64::from(w) - 0.5) * self.vspan(f))
    }

    fn x_of(&self, f: &SpectrumFrame, hz: f64, w: f32) -> f32 {
        ((hz - f64::from(f.center_hz)) / self.vspan(f) * f64::from(w)) as f32 + w / 2.0
    }

    /// The CW tuner meter: top of the scope, its right edge on the VFO line.
    pub fn cw_meter_rect(&self, w: f32) -> Option<Rectangle> {
        if self.cw_bw.is_none() || !self.show_cw_tuner || self.level.is_none() {
            return None;
        }
        let strip_w = (w * 0.3).clamp(110.0, 230.0);
        let x1 = w / 2.0 - 3.0;
        Some(Rectangle::new(
            Point::new(x1 - strip_w, 3.0),
            Size::new(strip_w, CW_BAR_H + 6.0),
        ))
    }

    /// Spot label boxes for a canvas of width `w` (lanes, never overlapping, kept clear of the CW meter).
    pub fn spot_layout(&self, w: f32) -> Vec<(Rectangle, Spot)> {
        let mut out = Vec::new();
        let Some(f) = self.frame.as_ref() else {
            return out;
        };
        if !self.show_spots || self.spots.is_empty() {
            return out;
        }
        let vspan = self.vspan(f);
        let (lo, hi) = (
            f64::from(f.center_hz) - vspan / 2.0,
            f64::from(f.center_hz) + vspan / 2.0,
        );
        let mut spots: Vec<&Spot> = self
            .spots
            .iter()
            .filter(|s| lo <= s.freq as f64 && s.freq as f64 <= hi)
            .collect();
        spots.sort_by_key(|s| (s.age, s.freq));
        let mut lane_end = [-1e9_f32; SPOT_LANES];
        let meter = self.cw_meter_rect(w);
        for spot in spots {
            let x = self.x_of(f, spot.freq as f64, w);
            let tw = text_width(&spot.call, 10.0) + 6.0;
            let left = (x - tw / 2.0).max(1.0).min(w - tw - 1.0);
            let lane_box = |i: usize| {
                Rectangle::new(
                    Point::new(left, 2.0 + i as f32 * SPOT_LANE_H),
                    Size::new(tw, SPOT_LANE_H - 1.0),
                )
            };
            let lane = (0..SPOT_LANES).find(|&i| {
                left > lane_end[i] + 2.0 && !meter.is_some_and(|m| intersects(&lane_box(i), &m))
            });
            let Some(lane) = lane else { continue }; // no room (or under the CW meter): skip, never overlap
            lane_end[lane] = left + tw;
            out.push((lane_box(lane), spot.clone()));
        }
        out
    }

    // ---- painting -----------------------------------------------------------------------------------------------

    fn paint(&self, frame: &mut Frame, size: Size) {
        let (w, h) = (size.width, size.height);
        frame.fill_rectangle(Point::ORIGIN, size, SCOPE_BG);
        let (Some(f), Some(level)) = (self.frame.as_deref(), self.level.as_deref()) else {
            frame.fill_text(label(
                self.message.clone(),
                Point::new(w / 2.0, h / 2.0),
                13.0,
                hex(0x6f819f),
                Font::DEFAULT,
                Alignment::Center,
                Vertical::Center,
            ));
            self.spot_boxes.borrow_mut().clear();
            return;
        };
        let ph = Self::plot_h(h);
        self.paint_trace(frame, level, w, ph);
        self.paint_axis(frame, f, w, ph);
        self.paint_plan(frame, f, w, ph);
        self.paint_spots(frame, w, ph);
        self.paint_cw_tuner(frame, f, w);
        let top = ph + AXIS_H + PLAN_H;
        if let Some(handle) = &self.waterfall {
            if h - top > 0.0 {
                frame.draw_image(
                    Rectangle::new(Point::new(0.0, top), Size::new(w, h - top)),
                    canvas::Image::new(handle.clone()).filter_method(image::FilterMethod::Linear),
                );
            }
        }
        self.paint_markers(frame, f, w, h);
        if self.transmitting {
            frame.fill_rectangle(
                Point::ORIGIN,
                size,
                Color::from_rgba8(5, 10, 20, 170.0 / 255.0),
            );
            frame.fill_text(label(
                "TX \u{2013} the radio sends no spectrum while transmitting",
                Point::new(12.0, 18.0),
                16.0,
                hex(0xff8a8a),
                BOLD,
                Alignment::Left,
                Vertical::Center,
            ));
        }
    }

    fn paint_trace(&self, frame: &mut Frame, level: &[f32], w: f32, ph: f32) {
        let grid = Stroke::default().with_color(hex(0x142238)).with_width(1.0);
        for i in 1..4 {
            let y = (ph * i as f32 / 4.0).floor();
            frame.stroke(&Path::line(Point::new(0.0, y), Point::new(w, y)), grid);
        }
        let n = level.len();
        if n == 0 || w <= 0.0 {
            return;
        }
        let tl = self.trace_levels(level);
        let m = if (w as usize) < n {
            (w as usize).max(2)
        } else {
            n.max(2)
        };
        let zoom = self.zoom as f32;
        let pts: Vec<Point> = (0..m)
            .map(|k| {
                let x = w * k as f32 / (m - 1) as f32;
                let idx = (n - 1) as f32 / 2.0 + (x / w - 0.5) * (n - 1) as f32 / zoom;
                let i0 = (idx.floor().max(0.0) as usize).min(n - 1);
                let i1 = (i0 + 1).min(n - 1);
                let t = (idx - i0 as f32).clamp(0.0, 1.0);
                let y = tl[i0] + (tl[i1] - tl[i0]) * t;
                Point::new(x, ph - 2.0 - y * (ph - 6.0))
            })
            .collect();
        let fill = Path::new(|b| {
            b.move_to(Point::new(0.0, ph));
            for p in &pts {
                b.line_to(*p);
            }
            b.line_to(Point::new(w, ph));
            b.close();
        });
        frame.fill(&fill, with_alpha(self.trace_color, 60));
        let line = Path::new(|b| {
            b.move_to(pts[0]);
            for p in &pts[1..] {
                b.line_to(*p);
            }
        });
        frame.stroke(
            &line,
            Stroke::default()
                .with_color(self.trace_color)
                .with_width(1.2),
        );
    }

    fn paint_axis(&self, frame: &mut Frame, f: &SpectrumFrame, w: f32, ph: f32) {
        frame.fill_rectangle(Point::new(0.0, ph), Size::new(w, AXIS_H), hex(0x0b1220));
        let vspan = self.vspan(f);
        let step = f64::from(nice_step(vspan, 8));
        let (c, lo) = (f64::from(f.center_hz), f64::from(f.center_hz) - vspan / 2.0);
        let mut hz = (lo / step).ceil() * step;
        let tick = Stroke::default().with_color(hex(0x22324f)).with_width(1.0);
        while hz <= c + vspan / 2.0 {
            let x = self.x_of(f, hz, w).floor();
            frame.stroke(
                &Path::line(Point::new(x, 0.0), Point::new(x, ph + 4.0)),
                tick,
            );
            let lx = x.max(34.0).min(w - 34.0);
            frame.fill_text(label(
                format!("{:.3}", hz / 1e6),
                Point::new(lx, ph + 2.0 + (AXIS_H - 2.0) / 2.0),
                11.0,
                hex(0x8ea0bd),
                Font::DEFAULT,
                Alignment::Center,
                Vertical::Center,
            ));
            hz += step;
        }
    }

    fn paint_plan(&self, frame: &mut Frame, f: &SpectrumFrame, w: f32, ph: f32) {
        let vspan = self.vspan(f);
        let (lo, hi) = (
            f64::from(f.center_hz) - vspan / 2.0,
            f64::from(f.center_hz) + vspan / 2.0,
        );
        let y = ph + AXIS_H;
        for seg in &self.plan {
            if (seg.hi as f64) < lo || (seg.lo as f64) > hi {
                continue;
            }
            let x1 = self.x_of(f, (seg.lo as f64).max(lo), w);
            let x2 = self.x_of(f, (seg.hi as f64).min(hi), w);
            let width = (x2 - x1).max(1.0);
            frame.fill_rectangle(
                Point::new(x1, y),
                Size::new(width, PLAN_H),
                plan_color(seg.kind),
            );
            frame.stroke(
                &Path::line(Point::new(x1, y), Point::new(x1, y + PLAN_H)),
                Stroke::default().with_color(SCOPE_BG).with_width(1.0),
            );
            // label sits in the visible part of the segment; pick the longest text that fits
            let (vis_l, vis_r) = (x1.max(0.0), (x1 + width).min(w));
            if let Some(text) = plan_labels(seg.kind)
                .iter()
                .find(|s| text_width(s, 10.0) + 6.0 <= vis_r - vis_l)
            {
                frame.fill_text(label(
                    *text,
                    Point::new((vis_l + vis_r) / 2.0, y + PLAN_H / 2.0),
                    10.0,
                    Color::WHITE,
                    BOLD,
                    Alignment::Center,
                    Vertical::Center,
                ));
            }
        }
    }

    fn spot_color_of(&self, spot: &Spot) -> Color {
        self.spot_color.unwrap_or_else(|| {
            let mode = spot.mode.to_uppercase();
            hex(SPOT_COLORS
                .iter()
                .find(|(m, _)| *m == mode)
                .map(|(_, c)| *c)
                .unwrap_or(SPOT_OTHER_COLOR))
        })
    }

    fn paint_spots(&self, frame: &mut Frame, w: f32, ph: f32) {
        let boxes = self.spot_layout(w);
        for (b, spot) in &boxes {
            let x = self
                .x_of(
                    self.frame.as_deref().expect("spots need a frame"),
                    spot.freq as f64,
                    w,
                )
                .floor();
            let color = with_alpha(
                self.spot_color_of(spot),
                if spot.age <= 20 { 255 } else { 140 },
            );
            frame.stroke(
                &Path::line(Point::new(x, b.y + b.height), Point::new(x, ph)),
                Stroke::default()
                    .with_color(with_alpha(color, 110))
                    .with_width(1.0),
            );
            frame.fill_rectangle(
                b.position(),
                b.size(),
                Color::from_rgba8(5, 10, 20, 215.0 / 255.0),
            );
            let edge = if spot.alert { Color::WHITE } else { color };
            frame.stroke(
                &Path::rectangle(b.position(), b.size()),
                Stroke::default().with_color(edge).with_width(1.0),
            );
            frame.fill_text(label(
                spot.call.clone(),
                b.center(),
                10.0,
                edge,
                Font::DEFAULT,
                Alignment::Center,
                Vertical::Center,
            ));
        }
        *self.spot_boxes.borrow_mut() = boxes;
    }

    /// Vertical bars centred on the CW target: the spectrum over the passband (and a bit more), the bar of the
    /// strongest signal coloured by how well it is aligned, and its offset in Hz.
    fn paint_cw_tuner(&self, frame: &mut Frame, f: &SpectrumFrame, w: f32) {
        let Some(rect) = self.cw_meter_rect(w) else {
            return;
        };
        let bw = self.cw_bw.unwrap_or(0) as f64;
        let half = cwtuner::window_half_width(bw).min(self.vspan(f) / 2.0);
        let top = rect.y + 3.0;
        let (x0, x1) = (rect.x, rect.x + rect.width);
        frame.fill_rectangle(
            rect.position(),
            rect.size(),
            Color::from_rgba8(5, 10, 20, 190.0 / 255.0),
        );
        let n = self.cw_hold.len();
        let tune = self.cw_shown;
        let tune_color = |t: &CwTune| {
            if t.aligned {
                hex(0x3ddc97)
            } else if t.in_passband {
                hex(0xff8a4c)
            } else {
                hex(0xff5a5a)
            }
        };
        if n > 0 {
            let bar_w = (x1 - x0) / n as f32;
            let peak_i = tune.filter(|t| t.offset_hz.abs() < half).map(|t| {
                (((t.offset_hz + half) / (2.0 * half) * n as f64) as i64).clamp(0, n as i64 - 1)
                    as usize
            });
            for (i, &lvl) in self.cw_hold.iter().enumerate() {
                let offset = -half + (i as f64 + 0.5) * (2.0 * half / n as f64);
                let mut colour = if offset.abs() <= bw / 2.0 {
                    AMBER
                } else {
                    hex(0x55637d)
                };
                if Some(i) == peak_i {
                    if let Some(t) = &tune {
                        colour = tune_color(t);
                    }
                }
                let bh = (CW_BAR_H * lvl).max(2.0);
                frame.fill_rectangle(
                    Point::new(x0 + i as f32 * bar_w + 1.0, top + CW_BAR_H - bh),
                    Size::new((bar_w - 2.0).max(1.0), bh),
                    colour,
                );
            }
        }
        let (text, colour) = match &tune {
            None => ("CW  no signal".to_owned(), hex(0x6f819f)),
            Some(t) => (
                format!(
                    "{:+} Hz{}",
                    t.offset_hz.round() as i64,
                    if t.aligned { "  on tone" } else { "" }
                ),
                tune_color(t),
            ),
        };
        let lx = if x0 - 112.0 > 0.0 {
            x0 - 112.0
        } else {
            x1 + 8.0
        }; // label to the left of the meter
        let ly = top + CW_BAR_H / 2.0 - 8.0;
        frame.fill_rectangle(
            Point::new(lx, ly),
            Size::new(106.0, 16.0),
            Color::from_rgba8(5, 10, 20, 215.0 / 255.0),
        );
        frame.fill_text(label(
            text,
            Point::new(lx + 53.0, ly + 8.0),
            11.0,
            colour,
            BOLD,
            Alignment::Center,
            Vertical::Center,
        ));
    }

    fn paint_markers(&self, frame: &mut Frame, f: &SpectrumFrame, w: f32, h: f32) {
        if let Some((a, b)) = self.passband {
            let (lo, hi) = (a.min(b), a.max(b));
            let c = f64::from(f.center_hz);
            let x1 = self.x_of(f, c + lo as f64, w);
            let x2 = self.x_of(f, c + hi as f64, w);
            frame.fill_rectangle(
                Point::new(x1, 0.0),
                Size::new((x2 - x1).max(2.0), h),
                with_alpha(AMBER, 45),
            );
        }
        let x = (w / 2.0).floor();
        frame.stroke(
            &Path::line(Point::new(x, 0.0), Point::new(x, h)),
            Stroke::default().with_color(AMBER).with_width(1.4),
        );
    }

    /// Hover line + frequency readout (+ the spot under the cursor), not cached.
    fn paint_hover(&self, frame: &mut Frame, state: &CanvasState, size: Size) {
        let (w, h) = (size.width, size.height);
        let Some(hx) = state.hover_x else { return };
        let Some(hz) = self.hz_at(hx, w) else { return };
        frame.stroke(
            &Path::line(Point::new(hx.floor(), 0.0), Point::new(hx.floor(), h)),
            Stroke {
                line_dash: LineDash {
                    segments: &[1.0, 2.0],
                    offset: 0,
                },
                ..Stroke::default().with_color(Color::WHITE).with_width(1.0)
            },
        );
        let tx = (hx + 6.0).max(2.0).min(w - 90.0);
        frame.fill_rectangle(
            Point::new(tx - 2.0, 2.0),
            Size::new(84.0, 16.0),
            Color::from_rgba8(5, 10, 20, 200.0 / 255.0),
        );
        frame.fill_text(label(
            format!("{:.3} kHz", hz / 1000.0),
            Point::new(tx, 10.0),
            11.0,
            Color::WHITE,
            Font::DEFAULT,
            Alignment::Left,
            Vertical::Center,
        ));
        // tooltip of the spot under the cursor (Python: QToolTip)
        if let (Some(hy), true) = (state.hover_y, self.show_spots) {
            if let Some(spot) = hit_spot(&self.spot_layout(w), hx, hy) {
                let lines: Vec<String> = spot.describe().lines().map(str::to_owned).collect();
                let bw = lines
                    .iter()
                    .map(|l| text_width(l, 11.0) * 0.95)
                    .fold(0.0, f32::max)
                    + 12.0;
                let bh = lines.len() as f32 * 15.0 + 6.0;
                let x = (hx + 12.0).min(w - bw - 2.0).max(2.0);
                let y = (hy + 16.0).min(h - bh - 2.0).max(2.0);
                frame.fill_rectangle(
                    Point::new(x, y),
                    Size::new(bw, bh),
                    Color::from_rgba8(5, 10, 20, 235.0 / 255.0),
                );
                frame.stroke(
                    &Path::rectangle(Point::new(x, y), Size::new(bw, bh)),
                    Stroke::default().with_color(hex(0x22324f)).with_width(1.0),
                );
                for (i, line) in lines.into_iter().enumerate() {
                    frame.fill_text(label(
                        line,
                        Point::new(x + 6.0, y + 3.0 + i as f32 * 15.0),
                        11.0,
                        hex(0xdbe4f3),
                        Font::DEFAULT,
                        Alignment::Left,
                        Vertical::Top,
                    ));
                }
            }
        }
    }
}

/// Fill RGBA pixels with one colour.
fn fill_rgba(px: &mut [u8], c: [u8; 4]) {
    for (i, b) in px.iter_mut().enumerate() {
        *b = c[i % 4];
    }
}

fn intersects(a: &Rectangle, b: &Rectangle) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

fn hit_spot(boxes: &[(Rectangle, Spot)], x: f32, y: f32) -> Option<Spot> {
    boxes
        .iter()
        .find(|(b, _)| {
            b.x - 2.0 <= x
                && x <= b.x + b.width + 2.0
                && b.y - 1.0 <= y
                && y <= b.y + b.height + 1.0
        })
        .map(|(_, s)| s.clone())
}

/// Mouse interaction state of the canvas (hover x for the frequency readout).
#[derive(Debug, Default)]
pub struct CanvasState {
    pub hover_x: Option<f32>,
    pub hover_y: Option<f32>,
}

/// `canvas::Program` drawing the spectrum part of a [`SpectrumView`].
pub struct SpectrumCanvas<'a> {
    pub view: &'a SpectrumView,
}

impl canvas::Program<SpectrumEvent> for SpectrumCanvas<'_> {
    type State = CanvasState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<SpectrumEvent>> {
        let pos = cursor.position_in(bounds);
        match event {
            Event::Mouse(mouse::Event::CursorMoved { .. })
            | Event::Mouse(mouse::Event::CursorLeft) => {
                let (x, y) = (pos.map(|p| p.x), pos.map(|p| p.y));
                if (x, y) != (state.hover_x, state.hover_y) {
                    state.hover_x = x;
                    state.hover_y = y;
                    return Some(canvas::Action::request_redraw());
                }
                None
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let p = pos?;
                let v = self.view;
                if v.show_spots {
                    if let Some(spot) = hit_spot(&v.spot_layout(bounds.width), p.x, p.y) {
                        // exact spot frequency
                        return Some(
                            canvas::Action::publish(SpectrumEvent::TuneTo(spot.freq)).and_capture(),
                        );
                    }
                }
                let hz = v.hz_at(p.x, bounds.width)?;
                let hz = (hz / 10.0).round() as i64 * 10;
                Some(canvas::Action::publish(SpectrumEvent::TuneTo(hz)).and_capture())
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                pos?;
                let dy = match delta {
                    mouse::ScrollDelta::Lines { y, .. } | mouse::ScrollDelta::Pixels { y, .. } => {
                        *y
                    }
                };
                if dy == 0.0 {
                    return None;
                }
                Some(
                    canvas::Action::publish(SpectrumEvent::Step(if dy > 0.0 { 1 } else { -1 }))
                        .and_capture(),
                )
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let size = bounds.size();
        let main = self
            .view
            .cache
            .draw(renderer, size, |frame| self.view.paint(frame, size));
        let mut hover = Frame::new(renderer, size);
        self.view.paint_hover(&mut hover, state, size);
        vec![main, hover.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        mouse::Interaction::Crosshair
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(center: u32, span: u32, seq: u32, n: usize) -> SpectrumFrame {
        SpectrumFrame {
            center_hz: center,
            span_hz: span,
            seq,
            bins: vec![140; n],
        }
    }

    fn argmax_r(row: &[u8]) -> usize {
        // the strongest pixel = brightest red channel in the Classic map's top end
        let lum: Vec<u32> = row
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]))
            .collect();
        let mut k = 0;
        for (i, &v) in lum.iter().enumerate() {
            if v > lum[k] {
                k = i;
            }
        }
        k
    }

    #[test]
    fn lut_matches_numpy_interp() {
        let lut = make_lut("Classic");
        assert_eq!(lut[0], [2, 6, 28, 255]);
        assert_eq!(lut[255], [255, 70, 30, 255]);
        assert_eq!(make_lut("nope"), lut);
        assert_eq!(make_lut("Grayscale")[255], [255, 255, 255, 255]);
    }

    #[test]
    fn nice_step_and_leveler() {
        let s = nice_step(100_000.0, 8);
        assert!(s == 20_000 || s == 10_000);
        assert_eq!(nice_step(1e9, 8), 500_000);
        let mut lv = Leveler::default();
        let out = lv.update(&[140; 1024]);
        assert!(out.iter().all(|&v| (0.0..=1.0).contains(&v)));
        let mut sig = vec![140u8; 1024];
        sig[500] = 190;
        assert!(Leveler::default().update(&sig)[500] > 0.9);
    }

    #[test]
    fn spectrum_colours_include_red() {
        assert!(SPECTRUM_SCHEMES.iter().any(|(n, _)| *n == "Red"));
    }

    #[test]
    fn waterfall_shifts_when_vfo_changes() {
        let mut v = SpectrumView::new(8);
        let mut f = flat(7_000_000, 100_000, 1, 1024);
        f.bins[300] = 200;
        v.push(Arc::new(f));
        assert_eq!(argmax_r(v.waterfall_row(0).unwrap()), 300);
        let hz_per_bin: f64 = 100_000.0 / 1024.0;
        v.push(Arc::new(flat(
            7_000_000 + (50.0 * hz_per_bin).round() as u32,
            100_000,
            2,
            1024,
        )));
        // the old strong signal is now 50 bins further left, in the row below the new one
        assert_eq!(argmax_r(v.waterfall_row(1).unwrap()), 250);
    }

    #[test]
    fn tx_rows_keep_scrolling() {
        let mut v = SpectrumView::new(8);
        v.tx_row(); // nothing yet: no panic
        let mut f = flat(7_000_000, 100_000, 1, 256);
        f.bins[100] = 220;
        v.push(Arc::new(f));
        v.set_transmitting(true);
        assert!(v.is_transmitting());
        v.tx_row();
        let bg = v.background();
        assert!(v.waterfall_row(0).unwrap().as_chunks::<4>().0.iter().all(|p| *p == bg));
        assert_eq!(argmax_r(v.waterfall_row(1).unwrap()), 100);
    }

    #[test]
    fn spot_layout_hit_testing_and_band_plan() {
        let mut v = SpectrumView::new(8);
        v.push(Arc::new(flat(7_150_000, 100_000, 1, 1024)));
        v.set_plan(vec![
            PlanSegment::new(7_000_000, 7_040_000, 0),
            PlanSegment::new(7_060_000, 7_200_000, 2),
        ]);
        v.set_spots(vec![
            Spot::new(7_150_400, "AC4WW", "CW"),
            Spot::new(7_150_900, "SP9XYZ", "SSB"),
            Spot::new(8_000_000, "FAR", "CW"),
        ]);
        let boxes = v.spot_layout(800.0);
        let calls: std::collections::BTreeSet<_> =
            boxes.iter().map(|(_, s)| s.call.as_str()).collect();
        assert_eq!(calls, ["AC4WW", "SP9XYZ"].into_iter().collect()); // out-of-view spot not laid out
        *v.spot_boxes.borrow_mut() = boxes.clone();
        let (b, spot) = &boxes[0];
        assert_eq!(v.spot_at(b.center_x(), b.center_y()).as_ref(), Some(spot));
        assert!(v.spot_at(5.0, 400.0).is_none());
        v.set_show_spots(false);
        assert!(v.spot_layout(800.0).is_empty() && v.spot_at(b.center_x(), b.center_y()).is_none());
        assert_eq!(plan_labels(PLAN_DIGITAL)[0], "DIGITAL");
        assert_eq!(plan_color(99), hex(PLAN_OTHER_COLOR));
    }

    #[test]
    fn zoom_crops_and_maps_frequencies() {
        let mut v = SpectrumView::new(4);
        v.push(Arc::new(flat(7_000_000, 100_000, 1, 1024)));
        assert_eq!(v.hz_at(0.0, 1000.0), Some(6_950_000.0));
        v.set_zoom(4);
        assert_eq!(v.zoom(), 4);
        assert_eq!(v.hz_at(0.0, 1000.0), Some(6_987_500.0));
        v.set_zoom(3);
        assert_eq!(v.zoom(), 1);
    }

    #[test]
    fn noise_floor_recolours_history() {
        let mut v = SpectrumView::new(20);
        for i in 0..20 {
            let mut f = flat(7_030_000, 100_000, i, 1024);
            for (k, b) in f.bins.iter_mut().enumerate() {
                *b = 138 + (k % 5) as u8;
            }
            f.bins[600] = 200;
            f.bins[601] = 160; // a signal's flank: gamma changes its shade
            v.push(Arc::new(f));
        }
        let quiet = 254; // noise peak (142)
        v.set_noise_floor(false, -0.1, 1.0);
        let noisy = v.waterfall_row(0).unwrap()[quiet * 4..quiet * 4 + 4].to_vec();
        v.set_noise_floor(true, 0.0, 1.0);
        let dark = v.waterfall_row(0).unwrap()[quiet * 4..quiet * 4 + 4].to_vec();
        let sig = v.waterfall_row(0).unwrap()[600 * 4..600 * 4 + 4].to_vec();
        assert_ne!(noisy, v.background().to_vec());
        assert_eq!(dark, v.background().to_vec());
        assert_ne!(sig, v.background().to_vec());
        let before = v.waterfall_rgba.clone();
        v.set_noise_floor(true, 0.0, 2.0);
        assert_ne!(before, v.waterfall_rgba);
    }

    #[test]
    fn meter_rect_is_left_of_the_vfo_line() {
        let mut v = SpectrumView::new(8);
        assert!(v.cw_meter_rect(800.0).is_none());
        v.push(Arc::new(flat(7_030_000, 100_000, 1, 1024)));
        v.cw_bw = Some(500); // set directly: no analysis needed for the geometry
        let r = v.cw_meter_rect(800.0).unwrap();
        assert!(r.x + r.width <= 400.0 && r.y < 10.0 && r.x > 0.0);
        v.set_show_cw_tuner(false);
        assert!(v.cw_meter_rect(800.0).is_none());
    }
}
