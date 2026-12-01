//! Custom-drawn widgets: frequency display, S-meter, TX meter overlay. Port of `gui/widgets.py`. Owner: E.
//!
//! All are `canvas::Program`s over small state structs owned by the App; colours come from the active
//! [`crate::themes::Theme`] (Python `apply_palette`). Each emits its own small event type; the App maps it into
//! `Message` with `Element::map`.

use std::time::{Duration, Instant};

use iced::alignment::Vertical;
use iced::keyboard::{self, key::Named, Key};
use iced::mouse;
use iced::widget::canvas::{self, Cache, Event, Frame, Geometry, Path, Stroke, Text};
use iced::widget::{column, container, progress_bar, row, space, text};
use iced::{font, Color, Element, Font, Length, Pixels, Point, Rectangle, Renderer, Size};
use x6100_core::tci::dbm_to_s;

use crate::themes::{hex, ContainerKind, Theme};

/// "7.151.000" (clamped at 0).
pub fn format_freq(hz: i64) -> String {
    let hz = hz.max(0);
    let (mhz, rem) = (hz / 1_000_000, hz % 1_000_000);
    format!("{}.{:03}.{:03}", mhz, rem / 1000, rem % 1000)
}

/// A font with the given weight (default family).
pub fn weighted(weight: font::Weight) -> Font {
    Font {
        weight,
        ..Font::DEFAULT
    }
}

/// Bold default font.
pub const BOLD: Font = Font {
    weight: font::Weight::Bold,
    ..Font::DEFAULT
};
/// Semi-bold monospace (frequency digits, clock).
pub const MONO_SEMIBOLD: Font = Font {
    weight: font::Weight::Semibold,
    ..Font::MONOSPACE
};

/// Text for a canvas frame.
pub(crate) fn label(
    content: impl Into<String>,
    position: Point,
    size: f32,
    color: Color,
    font: Font,
    align_x: iced::widget::text::Alignment,
    align_y: Vertical,
) -> Text {
    Text {
        content: content.into(),
        position,
        size: Pixels(size),
        color,
        font,
        align_x,
        align_y,
        // Basic shaping takes the first face of the right weight, ignoring the family; on Windows that can be an
        // installed icon font whose digits are boxes. Advanced shaping resolves the family (e.g. Consolas Bold).
        shaping: iced::widget::text::Shaping::Advanced,
        ..Text::default()
    }
}

/// Colour with a different alpha (0..255, like `QColor.setAlpha`).
pub(crate) fn with_alpha(c: Color, alpha: u8) -> Color {
    Color {
        a: f32::from(alpha) / 255.0,
        ..c
    }
}

// ---- frequency display ---------------------------------------------------------------------------------------

/// Events of the [`FrequencyDisplay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreqEvent {
    /// Tune by this many Hz (wheel over a digit, click upper/lower half, Up/Down on the selected digit).
    Tune(i64),
    /// Double-click: ask for a typed frequency.
    Entered,
}

/// Big VFO readout. Wheel over a digit or click its upper/lower half tunes by that digit's place value; click
/// selects a digit (underlined); Left/Right move the selection, Up/Down tune it; double-click asks for entry.
#[derive(Debug)]
pub struct FrequencyDisplay {
    pub freq: i64,
    pub locked: bool,
    pub theme: Theme,
    cache: Cache,
}

/// Per-widget interaction state (hovered digit, selected place value, last click for double-click detection).
#[derive(Debug, Default)]
pub struct FreqInteraction {
    pub hover: Option<usize>,
    pub selected_place: Option<i64>,
    pub last_click: Option<Instant>,
    /// last click position (double-click must land near the first one)
    pub last_click_pos: Option<Point>,
    /// clicked into (Qt keyboard focus): the arrow keys belong to the display until a click elsewhere
    pub focused: bool,
}

/// Max time between the two clicks of a double-click.
pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// One digit of the readout: index in the formatted text, cell, place value (1, 10, 100, ...).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DigitCell {
    pub index: usize,
    pub rect: Rectangle,
    pub place: i64,
}

impl FrequencyDisplay {
    pub const MIN_HEIGHT: f32 = 86.0;
    /// DejaVu Sans Mono advance width per em.
    const ADVANCE: f32 = 0.602;

    pub fn new(theme: Theme) -> Self {
        Self {
            freq: 0,
            locked: false,
            theme,
            cache: Cache::new(),
        }
    }

    pub fn set_freq(&mut self, hz: i64) {
        if hz != self.freq {
            self.freq = hz;
            self.cache.clear();
        }
    }

    pub fn set_locked(&mut self, locked: bool) {
        if locked != self.locked {
            self.locked = locked;
            self.cache.clear();
        }
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.cache.clear();
    }

    pub fn view(&self) -> iced::Element<'_, FreqEvent> {
        canvas::Canvas::new(self)
            .width(Length::Fill)
            .height(Length::Fixed(Self::MIN_HEIGHT))
            .into()
    }

    /// Font size that fits the formatted text into `size` (Qt used 44 pt, about 58 px).
    fn font_size(text_len: usize, size: Size) -> f32 {
        let by_width = size.width / (text_len.max(1) as f32 * Self::ADVANCE * 1.04);
        58.0_f32.min(size.height * 0.72).min(by_width).max(8.0)
    }

    /// (font size, char width, x0) of the centred text.
    fn metrics(&self, size: Size) -> (f32, f32, f32) {
        let len = format_freq(self.freq).chars().count();
        let fs = Self::font_size(len, size);
        let cw = fs * Self::ADVANCE;
        (fs, cw, (size.width - cw * len as f32) / 2.0)
    }

    /// Every digit of the formatted text with its cell and place value.
    pub fn digits(&self, size: Size) -> Vec<DigitCell> {
        let text = format_freq(self.freq);
        let (_, cw, x0) = self.metrics(size);
        let mut place = text.chars().filter(char::is_ascii_digit).count() as u32;
        let mut out = Vec::new();
        for (i, ch) in text.chars().enumerate() {
            if ch.is_ascii_digit() {
                place -= 1;
                out.push(DigitCell {
                    index: i,
                    rect: Rectangle::new(
                        Point::new(x0 + i as f32 * cw, 0.0),
                        Size::new(cw, size.height),
                    ),
                    place: 10_i64.pow(place),
                });
            }
        }
        out
    }

    /// The digit under x: (char index, place value).
    pub fn hit(&self, size: Size, x: f32) -> Option<(usize, i64)> {
        self.digits(size)
            .into_iter()
            .find(|d| d.rect.x <= x && x < d.rect.x + d.rect.width)
            .map(|d| (d.index, d.place))
    }

    fn draw_digits(&self, frame: &mut Frame, size: Size) {
        let t = &self.theme;
        let bg = Path::rounded_rectangle(
            Point::new(0.5, 0.5),
            Size::new(size.width - 1.0, size.height - 1.0),
            8.0.into(),
        );
        frame.fill(&bg, t.panel);
        frame.stroke(&bg, Stroke::default().with_color(t.edge).with_width(1.0));
        let text = format_freq(self.freq);
        let (fs, cw, x0) = self.metrics(size);
        for (i, ch) in text.chars().enumerate() {
            let color = if ch.is_ascii_digit() && !self.locked {
                t.accent
            } else {
                t.dim
            };
            frame.fill_text(label(
                ch.to_string(),
                Point::new(x0 + (i as f32 + 0.5) * cw, size.height / 2.0),
                fs,
                color,
                MONO_SEMIBOLD,
                iced::widget::text::Alignment::Center,
                Vertical::Center,
            ));
        }
    }
}

impl canvas::Program<FreqEvent> for FrequencyDisplay {
    type State = FreqInteraction;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<FreqEvent>> {
        let size = bounds.size();
        let pos = cursor.position_in(bounds);
        match event {
            Event::Mouse(mouse::Event::CursorMoved { .. })
            | Event::Mouse(mouse::Event::CursorLeft) => {
                let hover = pos.and_then(|p| self.hit(size, p.x)).map(|h| h.0);
                if hover != state.hover {
                    state.hover = hover;
                    return Some(canvas::Action::request_redraw());
                }
                None
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                let p = pos?;
                let dy = match delta {
                    mouse::ScrollDelta::Lines { y, .. } | mouse::ScrollDelta::Pixels { y, .. } => {
                        *y
                    }
                };
                match self.hit(size, p.x) {
                    Some((_, place)) if !self.locked && dy != 0.0 => Some(
                        canvas::Action::publish(FreqEvent::Tune(if dy > 0.0 {
                            place
                        } else {
                            -place
                        }))
                        .and_capture(),
                    ),
                    _ => Some(canvas::Action::capture()),
                }
            }
            Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                let Some(p) = pos else {
                    if state.focused {
                        state.focused = false;
                        return Some(canvas::Action::request_redraw());
                    }
                    return None;
                };
                state.focused = true;
                let now = Instant::now();
                let double = *button == mouse::Button::Left
                    && state
                        .last_click
                        .is_some_and(|t| now.duration_since(t) <= DOUBLE_CLICK)
                    && state
                        .last_click_pos
                        .is_some_and(|q| (q.x - p.x).abs() < 6.0 && (q.y - p.y).abs() < 6.0);
                if *button == mouse::Button::Left {
                    // a double-click's second press is not a press (Qt delivers it as a double-click only)
                    state.last_click = if double { None } else { Some(now) };
                    state.last_click_pos = Some(p);
                }
                if double {
                    return Some(canvas::Action::publish(FreqEvent::Entered).and_capture());
                }
                let hit = self.hit(size, p.x);
                if let Some((_, place)) = hit {
                    state.selected_place = Some(place);
                }
                match hit {
                    Some((_, place)) if !self.locked && *button == mouse::Button::Left => {
                        let up = p.y < size.height / 2.0;
                        Some(
                            canvas::Action::publish(FreqEvent::Tune(if up {
                                place
                            } else {
                                -place
                            }))
                            .and_capture(),
                        )
                    }
                    _ => Some(canvas::Action::request_redraw().and_capture()),
                }
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: Key::Named(named),
                modifiers,
                ..
            }) if state.focused
                && !modifiers.control()
                && !modifiers.alt()
                && !modifiers.logo() =>
            {
                let places: Vec<i64> = self.digits(size).iter().map(|d| d.place).collect();
                if places.is_empty() {
                    return None;
                }
                let current = state
                    .selected_place
                    .and_then(|s| places.iter().position(|&p| p == s));
                match named {
                    Named::ArrowLeft | Named::ArrowRight => {
                        let right = *named == Named::ArrowRight;
                        let idx = match current {
                            None if right => 0,
                            None => places.len() - 1,
                            Some(i) if right => (i + 1).min(places.len() - 1),
                            Some(i) => i.saturating_sub(1),
                        };
                        state.selected_place = Some(places[idx]);
                        Some(canvas::Action::request_redraw().and_capture())
                    }
                    Named::ArrowUp | Named::ArrowDown => {
                        let place = match current {
                            Some(i) => places[i],
                            None => *places.last().unwrap_or(&1),
                        };
                        state.selected_place = Some(place);
                        if self.locked {
                            return Some(canvas::Action::request_redraw().and_capture());
                        }
                        let delta = if *named == Named::ArrowUp {
                            place
                        } else {
                            -place
                        };
                        Some(canvas::Action::publish(FreqEvent::Tune(delta)).and_capture())
                    }
                    _ => None,
                }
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
        let digits = self
            .cache
            .draw(renderer, size, |frame| self.draw_digits(frame, size));
        let mut overlay = Frame::new(renderer, size);
        let t = &self.theme;
        for d in self.digits(size) {
            if state.hover == Some(d.index) && !self.locked {
                let r = d.rect;
                overlay.fill_rectangle(
                    Point::new(r.x + 1.0, r.y + 8.0),
                    Size::new((r.width - 2.0).max(0.0), (r.height - 16.0).max(0.0)),
                    with_alpha(t.accent, 38),
                );
            }
            if state.focused && state.selected_place == Some(d.place) {
                let (r, y) = (d.rect, d.rect.y + d.rect.height - 6.0);
                overlay.stroke(
                    &Path::line(Point::new(r.x + 6.0, y), Point::new(r.x + r.width - 6.0, y)),
                    Stroke::default().with_color(t.accent).with_width(2.0),
                );
            }
        }
        vec![overlay.into_geometry(), digits]
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if state.hover.is_some() && !self.locked {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::default()
        }
    }
}

// ---- S-meter ---------------------------------------------------------------------------------------------------

/// S1..S9, +20, +40, +60 bar with a short peak hold and a dBm readout.
#[derive(Debug)]
pub struct SMeter {
    pub dbm: f64,
    /// peak hold fraction 0..1 (falls 0.01 per update)
    pub peak: f64,
    pub theme: Theme,
    cache: Cache,
}

impl SMeter {
    pub const MIN_HEIGHT: f32 = 46.0;

    pub fn new(theme: Theme) -> Self {
        Self {
            dbm: -140.0,
            peak: 0.0,
            theme,
            cache: Cache::new(),
        }
    }

    pub fn set_dbm(&mut self, dbm: f64) {
        self.dbm = dbm;
        let (_, frac) = dbm_to_s(dbm);
        self.peak = frac.max(self.peak - 0.01);
        self.cache.clear();
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.cache.clear();
    }

    pub fn view<Message: 'static>(&self) -> iced::Element<'_, Message> {
        canvas::Canvas::new(self)
            .width(Length::Fill)
            .height(Length::Fixed(Self::MIN_HEIGHT))
            .into()
    }

    /// Bar colour for a fraction: green up to S9 (0.6), accent up to +20, red above.
    pub fn bar_color(&self, frac: f64) -> Color {
        if frac <= 0.6 {
            self.theme.green
        } else if frac <= 0.8 {
            self.theme.accent
        } else {
            self.theme.red
        }
    }

    fn paint(&self, frame: &mut Frame, size: Size) {
        use iced::widget::text::Alignment;
        let t = &self.theme;
        let (w, h) = (size.width, size.height);
        frame.fill_rectangle(Point::ORIGIN, size, t.panel);
        let (s_label, frac) = dbm_to_s(self.dbm);
        let frac = frac.clamp(0.0, 1.0) as f32;
        let bar = Rectangle::new(
            Point::new(10.0, 8.0),
            Size::new((w - 150.0).max(10.0), 14.0),
        );
        let bar_path = Path::rounded_rectangle(bar.position(), bar.size(), 3.0.into());
        frame.fill(&bar_path, t.meter_bg);
        frame.stroke(
            &bar_path,
            Stroke::default().with_color(t.edge).with_width(1.0),
        );
        if frac > 0.0 {
            let fill = Path::rounded_rectangle(
                bar.position(),
                Size::new(bar.width * frac, bar.height),
                3.0.into(),
            );
            frame.fill(&fill, self.bar_color(f64::from(frac)));
        }
        let x = bar.x + bar.width * self.peak.clamp(0.0, 1.0) as f32;
        frame.stroke(
            &Path::line(Point::new(x, bar.y), Point::new(x, bar.y + bar.height)),
            Stroke::default().with_color(t.peak).with_width(2.0),
        );
        for s in [1.0_f32, 3.0, 5.0, 7.0, 9.0] {
            let xx = bar.x + bar.width * ((s - 1.0) / 8.0 * 0.6);
            frame.fill_text(label(
                format!("{s}"),
                Point::new(xx, 31.0),
                11.0,
                t.dim,
                Font::DEFAULT,
                Alignment::Center,
                Vertical::Center,
            ));
        }
        for plus in [20.0_f32, 40.0, 60.0] {
            let xx = bar.x + bar.width * (0.6 + plus / 60.0 * 0.4);
            frame.fill_text(label(
                format!("+{plus}"),
                Point::new(xx, 31.0),
                11.0,
                t.dim,
                Font::DEFAULT,
                Alignment::Center,
                Vertical::Center,
            ));
        }
        frame.fill_text(label(
            s_label,
            Point::new(w - 70.0, h / 2.0),
            20.0,
            t.accent,
            weighted(font::Weight::Semibold),
            Alignment::Right,
            Vertical::Center,
        ));
        frame.fill_text(label(
            format!("{} dBm", self.dbm.round() as i64),
            Point::new(w - 6.0, h / 2.0),
            12.0,
            t.dim,
            Font::DEFAULT,
            Alignment::Right,
            Vertical::Center,
        ));
    }
}

impl<Message> canvas::Program<Message> for SMeter {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let size = bounds.size();
        vec![self
            .cache
            .draw(renderer, size, |frame| self.paint(frame, size))]
    }
}

// ---- TX meter --------------------------------------------------------------------------------------------------

/// Power / SWR / ALC overlay shown over the spectrum while transmitting (never takes focus).
#[derive(Debug, Clone)]
pub struct TxMeter {
    pub visible: bool,
    pub since: Option<Instant>,
    pub power: f64,
    pub swr: f64,
    pub alc: f64,
    /// current power full scale, one of POWER_SCALES (grows, reset on begin)
    pub scale: f64,
}

impl TxMeter {
    pub const POWER_SCALES: [f64; 5] = [5.0, 10.0, 25.0, 50.0, 100.0];
    pub const SWR_MAX: f64 = 3.0;
    pub const SWR_WARN: f64 = 2.0;
    pub const SWR_RED: f64 = 2.5;
    pub const ALC_MAX: f64 = 10.0;
    /// grey, light green, light blue, amber, red
    pub const COL_PWR: Color = hex(0x9aa5b8);
    pub const COL_SWR_OK: Color = hex(0x7ee2a8);
    pub const COL_ALC: Color = hex(0x7cc4ff);
    pub const COL_AMBER: Color = hex(0xf0a830);
    pub const COL_RED: Color = hex(0xff5a5a);

    pub fn new() -> Self {
        Self {
            visible: false,
            since: None,
            power: 0.0,
            swr: 1.0,
            alc: 0.0,
            scale: Self::POWER_SCALES[0],
        }
    }

    /// Show, start the elapsed clock, reset the power scale.
    pub fn begin(&mut self) {
        self.since = Some(Instant::now());
        self.scale = Self::POWER_SCALES[0];
        self.update_values(0.0, 1.0, 0.0);
        self.visible = true;
    }

    pub fn end(&mut self) {
        self.visible = false;
    }

    pub fn update_values(&mut self, power: f64, swr: f64, alc: f64) {
        // grow only, so it does not jump
        while power > self.scale * 0.9 && self.scale < Self::POWER_SCALES[4] {
            self.scale = Self::POWER_SCALES
                .iter()
                .copied()
                .find(|&s| s > self.scale)
                .unwrap_or(self.scale);
        }
        self.power = power;
        self.swr = swr;
        self.alc = alc;
    }

    /// "MM:SS.s" since `begin`.
    pub fn elapsed_text(&self) -> String {
        let t = self
            .since
            .map(|s| s.elapsed().as_secs_f64())
            .unwrap_or(0.0)
            .max(0.0);
        format!("{:02}:{:04.1}", (t / 60.0).floor() as u64, t % 60.0)
    }

    /// Bar fractions 0..1: (power, swr, alc).
    pub fn fractions(&self) -> (f32, f32, f32) {
        let pwr = (self.power / self.scale).clamp(0.0, 1.0);
        let swr = ((self.swr - 1.0).max(0.0) / (Self::SWR_MAX - 1.0)).min(1.0);
        let alc = (self.alc / Self::ALC_MAX).clamp(0.0, 1.0);
        (pwr as f32, swr as f32, alc as f32)
    }

    /// SWR colour: light green, amber above SWR_WARN, red from SWR_RED.
    pub fn swr_color(&self) -> Color {
        if self.swr >= Self::SWR_RED {
            Self::COL_RED
        } else if self.swr > Self::SWR_WARN {
            Self::COL_AMBER
        } else {
            Self::COL_SWR_OK
        }
    }

    pub fn view<Message: 'static>(&self, theme: &Theme) -> iced::Element<'_, Message> {
        let t = *theme;
        let fg = hex(0xdbe4f3);
        let (pwr, swr, alc) = self.fractions();
        let line = |name: &'static str,
                    frac: f32,
                    color: Color,
                    value: String,
                    value_color: Color|
         -> Element<'_, Message> {
            row![
                text(name)
                    .size(17)
                    .font(BOLD)
                    .color(fg)
                    .width(Length::Fixed(48.0)),
                progress_bar(0.0..=1.0, frac)
                    .length(Length::Fixed(240.0))
                    .girth(Length::Fixed(18.0))
                    .style(move |_| progress_bar::Style {
                        background: hex(0x0a1120).into(),
                        bar: color.into(),
                        border: iced::Border {
                            color: hex(0x22324f),
                            width: 1.0,
                            radius: 4.0.into()
                        },
                    }),
                text(value)
                    .size(17)
                    .font(BOLD)
                    .color(value_color)
                    .width(Length::Fixed(90.0))
                    .align_x(iced::alignment::Horizontal::Right),
            ]
            .spacing(12)
            .align_y(iced::Alignment::Center)
            .into()
        };
        let swr_col = self.swr_color();
        let body = column![
            row![
                text("\u{25cf} TRANSMITTING")
                    .size(19)
                    .font(BOLD)
                    .color(Self::COL_RED),
                space::horizontal(),
                text(self.elapsed_text()).size(19).font(BOLD).color(fg),
            ]
            .align_y(iced::Alignment::Center),
            line(
                "PWR",
                pwr,
                Self::COL_PWR,
                format!("{:.1} W", self.power),
                fg
            ),
            line("SWR", swr, swr_col, format!("{:.2}", self.swr), swr_col),
            line("ALC", alc, Self::COL_ALC, format!("{:.1}", self.alc), fg),
        ]
        .spacing(8)
        .width(Length::Fixed(414.0));
        container(body)
            .padding([12, 16])
            .style(move |_| t.container_style(ContainerKind::TxMeter))
            .into()
    }
}

impl Default for TxMeter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::themes::MIDNIGHT;

    #[test]
    fn freq_format() {
        assert_eq!(format_freq(7_151_000), "7.151.000");
        assert_eq!(format_freq(14_074_123), "14.074.123");
        assert_eq!(format_freq(-5), "0.000.000");
        assert_eq!(format_freq(0), "0.000.000");
    }

    #[test]
    fn digits_have_place_values_and_hit_testing() {
        let mut f = FrequencyDisplay::new(MIDNIGHT);
        f.set_freq(14_074_000);
        let size = Size::new(800.0, 86.0);
        let d = f.digits(size);
        assert_eq!(d.len(), 8);
        assert_eq!(d[0].place, 10_000_000);
        assert_eq!(d[7].place, 1);
        let mid = d[2].rect.center_x();
        assert_eq!(f.hit(size, mid), Some((d[2].index, 100_000)));
        assert_eq!(f.hit(size, 1.0), None);
        // centred
        let left = d[0].rect.x;
        let right = d[7].rect.x + d[7].rect.width;
        assert!((left - (800.0 - right)).abs() < 1.0);
    }

    #[test]
    fn smeter_peak_holds_and_falls() {
        let mut m = SMeter::new(MIDNIGHT);
        m.set_dbm(-73.0);
        let p = m.peak;
        assert!(p > 0.55);
        m.set_dbm(-140.0);
        assert!((m.peak - (p - 0.01)).abs() < 1e-9);
        assert_eq!(m.bar_color(0.5), MIDNIGHT.green);
        assert_eq!(m.bar_color(0.7), MIDNIGHT.accent);
        assert_eq!(m.bar_color(0.9), MIDNIGHT.red);
    }

    #[test]
    fn tx_meter_scale_grows_and_swr_colours() {
        let mut m = TxMeter::new();
        m.begin();
        assert!(m.visible && m.scale == 5.0);
        m.update_values(8.0, 1.2, 1.0);
        assert_eq!(m.scale, 10.0);
        m.update_values(1.0, 1.2, 1.0);
        assert_eq!(m.scale, 10.0); // grows only
        m.update_values(30.0, 1.2, 1.0);
        assert_eq!(m.scale, 50.0);
        assert_eq!(m.swr_color(), TxMeter::COL_SWR_OK);
        m.update_values(1.0, 2.2, 0.0);
        assert_eq!(m.swr_color(), TxMeter::COL_AMBER);
        m.update_values(1.0, 2.5, 0.0);
        assert_eq!(m.swr_color(), TxMeter::COL_RED);
        let (_, swr, _) = m.fractions();
        assert!((swr - 0.75).abs() < 1e-6);
        m.begin();
        assert_eq!(m.scale, 5.0);
        assert!(m.elapsed_text().starts_with("00:00."));
        m.end();
        assert!(!m.visible);
    }
}
