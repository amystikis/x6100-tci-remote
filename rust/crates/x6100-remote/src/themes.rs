//! Colour themes for the whole window. Port of `gui/themes.py` (Qt style sheet -> iced `Theme` + per-widget
//! style functions). The spectrum and waterfall keep their own dark "scope" look in every theme. Owner: E.

use iced::widget::{button, container};
use iced::{Background, Border, Color, Shadow};

/// Same fields as the Python dataclass; colours as `iced::Color`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub name: &'static str,
    pub bg: Color,
    pub text: Color,
    pub muted: Color,
    pub panel: Color,
    pub edge: Color,
    pub edge2: Color,
    pub btn: Color,
    pub btn_hover: Color,
    pub btn_off_bg: Color,
    pub btn_off_text: Color,
    pub accent: Color,
    pub accent_text: Color,
    pub green: Color,
    pub red: Color,
    pub dim: Color,
    pub on_bg: Color,
    pub on_text: Color,
    pub ptt: Color,
    pub ptt_edge: Color,
    pub ptt_off_bg: Color,
    pub ptt_off_edge: Color,
    pub meter_bg: Color,
    pub peak: Color,
}

/// `#rrggbb` -> Color (const so the themes can be consts).
pub const fn hex(rgb: u32) -> Color {
    Color::from_rgb8(
        ((rgb >> 16) & 0xff) as u8,
        ((rgb >> 8) & 0xff) as u8,
        (rgb & 0xff) as u8,
    )
}

pub const MIDNIGHT: Theme = Theme {
    name: "Midnight",
    bg: hex(0x0b1220),
    text: hex(0xdbe4f3),
    muted: hex(0x8ea0bd),
    panel: hex(0x0e1626),
    edge: hex(0x22324f),
    edge2: hex(0x2a3a58),
    btn: hex(0x1b2a44),
    btn_hover: hex(0x24365a),
    btn_off_bg: hex(0x121c30),
    btn_off_text: hex(0x55637d),
    accent: hex(0xf0a830),
    accent_text: hex(0x1a1204),
    green: hex(0x3ddc97),
    red: hex(0xff5a5a),
    dim: hex(0x5b6b88),
    on_bg: hex(0x1f3d33),
    on_text: hex(0xbff5dc),
    ptt: hex(0x5a1f1f),
    ptt_edge: hex(0x8a2d2d),
    ptt_off_bg: hex(0x241618),
    ptt_off_edge: hex(0x3a2326),
    meter_bg: hex(0x0a1120),
    peak: hex(0xdbe4f3),
};

pub const DARK: Theme = Theme {
    name: "Dark",
    bg: hex(0x1e1e1e),
    text: hex(0xe2e2e2),
    muted: hex(0xa0a0a0),
    panel: hex(0x262626),
    edge: hex(0x3c3c3c),
    edge2: hex(0x4a4a4a),
    btn: hex(0x333333),
    btn_hover: hex(0x424242),
    btn_off_bg: hex(0x262626),
    btn_off_text: hex(0x6a6a6a),
    accent: hex(0xf0a830),
    accent_text: hex(0x1a1204),
    green: hex(0x4cd08a),
    red: hex(0xff6060),
    dim: hex(0x6e6e6e),
    on_bg: hex(0x1f3d2c),
    on_text: hex(0xc4f2d6),
    ptt: hex(0x5a2222),
    ptt_edge: hex(0x8a3030),
    ptt_off_bg: hex(0x2a1c1c),
    ptt_off_edge: hex(0x3e2a2a),
    meter_bg: hex(0x181818),
    peak: hex(0xe2e2e2),
};

pub const LIGHT: Theme = Theme {
    name: "Light",
    bg: hex(0xf1f3f7),
    text: hex(0x1c2433),
    muted: hex(0x56627a),
    panel: hex(0xffffff),
    edge: hex(0xc2cad8),
    edge2: hex(0xb3bdce),
    btn: hex(0xe2e7f0),
    btn_hover: hex(0xd3dae8),
    btn_off_bg: hex(0xeceff5),
    btn_off_text: hex(0xa3adbf),
    accent: hex(0xc77700),
    accent_text: hex(0xffffff),
    green: hex(0x14995c),
    red: hex(0xd63030),
    dim: hex(0x8a95aa),
    on_bg: hex(0xcdeedd),
    on_text: hex(0x0d5c38),
    ptt: hex(0xe8b4b4),
    ptt_edge: hex(0xc25a5a),
    ptt_off_bg: hex(0xf0e4e4),
    ptt_off_edge: hex(0xdcc4c4),
    meter_bg: hex(0xe9edf4),
    peak: hex(0x1c2433),
};

/// Only red tones, for dark-adapted eyes.
pub const NIGHT_RED: Theme = Theme {
    name: "Night red",
    bg: hex(0x0a0000),
    text: hex(0xe0786a),
    muted: hex(0xa65349),
    panel: hex(0x140404),
    edge: hex(0x4a1414),
    edge2: hex(0x5a1c1c),
    btn: hex(0x2a0b0b),
    btn_hover: hex(0x3d1212),
    btn_off_bg: hex(0x160505),
    btn_off_text: hex(0x6a2c28),
    accent: hex(0xff4d3d),
    accent_text: hex(0x1a0000),
    green: hex(0xff8a5c),
    red: hex(0xff2a2a),
    dim: hex(0x7a2f28),
    on_bg: hex(0x4a1a10),
    on_text: hex(0xffb199),
    ptt: hex(0x5a1010),
    ptt_edge: hex(0xa02020),
    ptt_off_bg: hex(0x1c0808),
    ptt_off_edge: hex(0x3a1414),
    meter_bg: hex(0x100202),
    peak: hex(0xe0786a),
};

pub const THEMES: [Theme; 4] = [MIDNIGHT, DARK, LIGHT, NIGHT_RED];
pub const DEFAULT_THEME: &str = "Midnight";

/// Theme by name, falling back to [`MIDNIGHT`].
pub fn by_name(name: &str) -> Theme {
    THEMES
        .iter()
        .copied()
        .find(|t| t.name == name)
        .unwrap_or(MIDNIGHT)
}

/// Which button look (Python: plain QPushButton, `:checked`, `#ptt`, `[on="true"]` radio-key state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Normal,
    /// checked toggle (accent background)
    Checked,
    /// a lit radio-key button (PRE/ATU/AB on)
    On,
    /// the PTT button (red); `Disabled` status uses ptt_off_*
    Ptt,
    /// PTT while keyed
    PttActive,
    /// the REC button while recording (Python: its own red `:checked` style)
    Rec,
    /// flat menu entry (menu bar items and drop-down rows)
    Menu,
}

/// Which container look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerKind {
    /// QGroupBox
    Group,
    /// frequency display / S-meter / input background
    Panel,
    /// the TX group frame (ptt_edge border)
    TxGroup,
    /// red "TRANSMITTING" banner
    TxBanner,
    /// UTC clock box
    Clock,
    /// TX meter overlay
    TxMeter,
    /// in-window dialog (settings, about, pairing, ...)
    Dialog,
    /// dimmed backdrop behind a dialog
    Backdrop,
    /// drop-down menu panel
    Menu,
    /// the status bar at the bottom / the menu bar at the top
    Bar,
}

/// The red used for "transmitting" everywhere (banner, PTT pressed, TX meter border).
pub const TX_RED: Color = hex(0xd42f2f);

fn border(color: Color, width: f32, radius: f32) -> Border {
    Border {
        color,
        width,
        radius: radius.into(),
    }
}

impl Theme {
    /// The iced theme (custom palette: background bg, text, primary accent, success green, danger red, ...).
    pub fn to_iced(self) -> iced::Theme {
        iced::Theme::custom(
            self.name,
            iced::theme::Palette {
                background: self.bg,
                text: self.text,
                primary: self.accent,
                success: self.green,
                warning: self.accent,
                danger: self.red,
            },
        )
    }

    /// True for the light theme (used to pick readable overlay colours).
    #[allow(dead_code)] // tests
    pub fn is_light(&self) -> bool {
        let c = self.bg;
        0.299 * c.r + 0.587 * c.g + 0.114 * c.b > 0.5
    }

    pub fn button_style(&self, kind: ButtonKind, status: button::Status) -> button::Style {
        use button::Status::*;
        let style = |bg: Color, text: Color, edge: Color, width: f32| button::Style {
            background: Some(Background::Color(bg)),
            text_color: text,
            border: border(edge, width, 6.0),
            shadow: Shadow::default(),
            snap: true,
        };
        match kind {
            ButtonKind::Normal => match status {
                Active => style(self.btn, self.text, self.edge2, 1.0),
                Hovered | Pressed => style(self.btn_hover, self.text, self.edge2, 1.0),
                Disabled => style(self.btn_off_bg, self.btn_off_text, self.edge2, 1.0),
            },
            ButtonKind::Checked => match status {
                Disabled => style(self.btn_off_bg, self.btn_off_text, self.accent, 1.0),
                _ => style(self.accent, self.accent_text, self.accent, 1.0),
            },
            ButtonKind::On => match status {
                Disabled => style(self.btn_off_bg, self.btn_off_text, self.edge2, 1.0),
                _ => style(self.on_bg, self.on_text, self.green, 1.0),
            },
            ButtonKind::Ptt => match status {
                Active | Hovered => style(self.ptt, self.text, self.ptt_edge, 1.0),
                Pressed => style(TX_RED, Color::WHITE, self.ptt_edge, 1.0),
                Disabled => style(self.ptt_off_bg, self.btn_off_text, self.ptt_off_edge, 1.0),
            },
            ButtonKind::PttActive => style(TX_RED, Color::WHITE, self.ptt_edge, 1.0),
            ButtonKind::Rec => match status {
                Disabled => style(self.btn_off_bg, self.btn_off_text, self.edge2, 1.0),
                _ => style(hex(0xb32323), Color::WHITE, hex(0xff5a5a), 1.0),
            },
            ButtonKind::Menu => {
                let bg = match status {
                    Hovered | Pressed => Some(Background::Color(self.btn_hover)),
                    _ => None,
                };
                let text = if status == Disabled {
                    self.btn_off_text
                } else {
                    self.text
                };
                button::Style {
                    background: bg,
                    text_color: text,
                    border: border(Color::TRANSPARENT, 0.0, 4.0),
                    shadow: Shadow::default(),
                    snap: true,
                }
            }
        }
    }

    pub fn container_style(&self, kind: ContainerKind) -> container::Style {
        let base = container::Style::default();
        match kind {
            ContainerKind::Group => container::Style {
                border: border(self.edge, 1.0, 8.0),
                ..base
            },
            ContainerKind::Panel | ContainerKind::Clock => container::Style {
                background: Some(Background::Color(self.panel)),
                border: border(self.edge, 1.0, 8.0),
                ..base
            },
            ContainerKind::TxGroup => container::Style {
                border: border(self.ptt_edge, 1.0, 8.0),
                ..base
            },
            ContainerKind::TxBanner => container::Style {
                background: Some(Background::Color(TX_RED)),
                text_color: Some(Color::WHITE),
                border: border(TX_RED, 0.0, 6.0),
                ..base
            },
            ContainerKind::TxMeter => container::Style {
                background: Some(Background::Color(Color::from_rgba8(
                    10,
                    17,
                    32,
                    235.0 / 255.0,
                ))),
                text_color: Some(hex(0xdbe4f3)),
                border: border(TX_RED, 2.0, 8.0),
                ..base
            },
            ContainerKind::Dialog | ContainerKind::Menu => container::Style {
                background: Some(Background::Color(self.bg)),
                text_color: Some(self.text),
                border: border(self.edge2, 1.0, 8.0),
                shadow: Shadow {
                    color: Color::from_rgba(0.0, 0.0, 0.0, 0.5),
                    offset: iced::Vector::new(0.0, 4.0),
                    blur_radius: 16.0,
                },
                ..base
            },
            ContainerKind::Backdrop => container::Style {
                background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.45))),
                ..base
            },
            ContainerKind::Bar => container::Style {
                background: Some(Background::Color(self.panel)),
                text_color: Some(self.text),
                border: border(self.edge, 1.0, 0.0),
                ..base
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn themes_have_unique_names_and_fall_back_to_midnight() {
        let names: Vec<_> = THEMES.iter().map(|t| t.name).collect();
        assert_eq!(names, ["Midnight", "Dark", "Light", "Night red"]);
        assert_eq!(by_name("nope").name, DEFAULT_THEME);
        assert_eq!(by_name("Night red"), NIGHT_RED);
        assert!(LIGHT.is_light() && !MIDNIGHT.is_light() && !NIGHT_RED.is_light());
    }

    #[test]
    fn hex_colours() {
        assert_eq!(hex(0xff0000), Color::from_rgb8(255, 0, 0));
        assert_eq!(MIDNIGHT.accent, Color::from_rgb8(0xf0, 0xa8, 0x30));
    }

    #[test]
    fn night_red_is_only_red_tones() {
        for c in [
            NIGHT_RED.bg,
            NIGHT_RED.text,
            NIGHT_RED.accent,
            NIGHT_RED.green,
            NIGHT_RED.dim,
            NIGHT_RED.on_text,
        ] {
            assert!(c.r >= c.g && c.r >= c.b, "{c:?}");
        }
    }
}
