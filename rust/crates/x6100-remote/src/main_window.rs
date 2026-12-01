//! The iced application: one [`App`] state, one [`Message`] enum, `update` / `view` / `subscription`.
//! Port of `gui/main_window.py`. Owner: E.
//!
//! Transmit safety is structural (CLAUDE.md), implemented here together with worker.rs:
//! * PTT is refused unless "Enable transmit controls" is ticked and the TCI link is up (`tci_up`).
//! * Auto-unkey: `tx_since` + `tx_limit_s`, checked by the 250 ms `iced::time::every` tick (and the 70 ms TX tick)
//!   while keyed.
//! * Focus loss (`window::Event::Unfocused`) unkeys unless keyed by the IPC hotkey (`ptt_external`).
//! * Unticking "Enable transmit" unkeys. Close request (`exit_on_close_request = false`): unkey, stop recording,
//!   save settings, `WorkerHandle::shutdown()` (which sends trx:0,false first), then `iced::exit()`.
//! * Hold-to-talk key (Space by default) via the runtime event subscription; key presses captured by a focused
//!   text input never reach it (so typing a space never keys the radio), presses are ignored while a dialog is
//!   open, and the release is always honoured but debounced 60 ms (auto-repeat sends release+press on some
//!   systems).
//! * The PTT button is hold-to-talk: it unkeys on release, when the pointer leaves it, and on any left-button
//!   release in the window.
//! * IPC `ptt on|toggle` goes through [`App::remote_command`]: the same guards; `ptt off` always unkeys.
//! * Auto mode, CW passband/tuner use `cwtuner::target_hz(mode, info.cw_pitch())` — the radio's `kt`, never a
//!   hard-coded 700.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iced::alignment::{Horizontal, Vertical};
use iced::keyboard::{self, key::Named, Key};
use iced::widget::{
    button, center, checkbox, column, container, mouse_area, opaque, pick_list, row, scrollable,
    slider, space, stack, text, text_input, tooltip, Column, Row,
};
use iced::{
    event, mouse, window, Alignment, Element, Font, Length, Padding, Point, Size, Subscription,
    Task,
};
use x6100_core::audiofile::{self, AudioData, FilePlayer};
use x6100_core::automode;
use x6100_core::cwtuner::target_hz;
use x6100_core::panelinfo::{InfoKind, PanelInfo, DEFAULT_CW_PITCH};
use x6100_core::spectrum::RadioKey;
use x6100_core::tci::{Arg, RadioState, TxSource};

use crate::audio::{self, MicSource, RxAudio};
use crate::ipc::{CommandServer, IpcRequest, PttAction};
use crate::settings::{self, BandMemory, Settings, WindowGeometry};
use crate::spectrum_view::{
    self, SpectrumEvent, SpectrumView, DEFAULT_ROWS, DEFAULT_SPECTRUM, DEFAULT_SPOTS,
    DEFAULT_WATERFALL, TX_ROW_MS, ZOOM_LEVELS,
};
use crate::themes::{self, hex, ButtonKind, ContainerKind, Theme};
use crate::widgets::{FreqEvent, FrequencyDisplay, SMeter, TxMeter, BOLD, MONO_SEMIBOLD};
use crate::worker::{EventStream, LinkStatus, WorkerCommand, WorkerEvent, WorkerHandle};

/// (name, lo Hz, hi Hz, default Hz, default mode)
pub const BANDS: [(&str, i64, i64, i64, &str); 11] = [
    ("160", 1_800_000, 2_000_000, 1_840_000, "lsb"),
    ("80", 3_500_000, 4_000_000, 3_700_000, "lsb"),
    ("60", 5_250_000, 5_450_000, 5_357_000, "lsb"),
    ("40", 7_000_000, 7_300_000, 7_100_000, "lsb"),
    ("30", 10_100_000, 10_150_000, 10_130_000, "usb"),
    ("20", 14_000_000, 14_350_000, 14_200_000, "usb"),
    ("17", 18_068_000, 18_168_000, 18_130_000, "usb"),
    ("15", 21_000_000, 21_450_000, 21_250_000, "usb"),
    ("12", 24_890_000, 24_990_000, 24_950_000, "usb"),
    ("10", 28_000_000, 29_700_000, 28_400_000, "usb"),
    ("6", 50_000_000, 54_000_000, 50_150_000, "usb"),
];
pub const MODE_LABELS: [(&str, &str); 10] = [
    ("lsb", "LSB"),
    ("usb", "USB"),
    ("cw", "CW"),
    ("cwr", "CWR"),
    ("am", "AM"),
    ("nfm", "FM"),
    ("digl", "DIGL"),
    ("digu", "DIGU"),
    ("dsb", "DSB"),
    ("wfm", "WFM"),
];
pub const STEPS: [(&str, i64); 9] = [
    ("1 Hz", 1),
    ("10 Hz", 10),
    ("100 Hz", 100),
    ("500 Hz", 500),
    ("1 kHz", 1000),
    ("5 kHz", 5000),
    ("9 kHz", 9000),
    ("10 kHz", 10000),
    ("100 kHz", 100000),
];
/// passband symmetric around the carrier
pub const DOUBLE_SIDEBAND_MODES: [&str; 4] = ["am", "dsb", "nfm", "wfm"];
pub const AGC_MODES: [&str; 5] = ["off", "long", "slow", "normal", "fast"];
/// How long a typed/clicked frequency target wins over the radio's echo.
pub const FREQ_TARGET_HOLD: Duration = Duration::from_millis(700);
/// Hold-to-talk release debounce.
pub const PTT_RELEASE_DEBOUNCE: Duration = Duration::from_millis(60);
/// Drive slider: at most one `drive` command per this interval while it moves (the final value is always sent).
pub const DRIVE_THROTTLE: Duration = Duration::from_millis(80);
/// Drive echoes from the radio are ignored this long after a local change (do not fight our own changes).
pub const DRIVE_LOCAL_HOLD: Duration = Duration::from_millis(800);
/// The radio dropping `trx` this long after keying means it ended the transmission itself.
pub const RADIO_UNKEY_GRACE: Duration = Duration::from_secs(1);
/// ATU tune: a long press starts a tune cycle, as on the radio's page.
pub const ATU_TUNE_HOLD: Duration = Duration::from_millis(1200);
/// Default auto-unkey limit and its range (s).
pub const DEFAULT_TX_LIMIT_S: u32 = 120;
pub const TX_LIMIT_RANGE: (u32, u32) = (5, 600);
/// Keys that already do something else in the app, so they cannot be the PTT key.
pub const RESERVED_KEYS: [&str; 5] = ["ArrowLeft", "ArrowRight", "Escape", "F11", "Tab"];
/// Modifier keys (never a PTT key).
const MODIFIER_KEYS: [&str; 7] = [
    "Control", "Alt", "AltGraph", "Meta", "Super", "Shift", "Hyper",
];
/// Lines kept in the protocol log / CW decoder view.
const LOG_MAX: usize = 2000;
const CW_VIEW_MAX_LINES: usize = 500;
/// Modes shown before the radio sent its modulation list.
const DEFAULT_MODES: [&str; 5] = ["lsb", "usb", "cw", "am", "nfm"];

/// Label of a TCI mode ("nfm" -> "FM"; unknown modes upper-cased).
pub fn mode_label(mode: &str) -> String {
    MODE_LABELS
        .iter()
        .find(|(m, _)| *m == mode)
        .map(|(_, l)| (*l).to_owned())
        .unwrap_or_else(|| mode.to_uppercase())
}

/// "x.x W" for a TCI drive value (0-100 maps linearly to 0.1-10 W; measured: drive 10 = 1.1 W).
pub fn power_text(drive: i64) -> String {
    format!("{:.1} W", 0.1 + 0.099 * drive as f64)
}

/// Python `"%g"` for the filter labels ("4k", "1.8k").
fn fmt_g(v: f64) -> String {
    let s = format!("{v}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

/// Name of a key for the PTT setting: "Space", "F5", "Insert", or the upper-cased character.
pub fn key_name(key: &Key) -> Option<String> {
    match key {
        Key::Named(Named::Space) => Some("Space".to_owned()),
        Key::Named(named) => Some(format!("{named:?}")),
        Key::Character(c) if c.trim().is_empty() => None,
        Key::Character(c) => Some(c.to_uppercase()),
        Key::Unidentified => None,
    }
}

/// True if this key name may be the PTT key.
pub fn usable_ptt_key(name: &str) -> bool {
    !name.is_empty() && !RESERVED_KEYS.contains(&name) && !MODIFIER_KEYS.contains(&name)
}

/// Frequency typed in MHz ("14.074", "7,1", "14 074 000" is not MHz but "14.074 000" is): Hz.
pub fn parse_mhz(text: &str) -> Option<i64> {
    let t: String = text
        .replace(',', ".")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let v: f64 = t.parse().ok()?;
    v.is_finite().then(|| (v * 1e6).round() as i64)
}

/// Pairing device name: "x6100-tci-remote on <host>", at most 32 characters, only letters, digits, " .-".
pub fn pair_name(host: &str) -> String {
    let name: String = format!("x6100-tci-remote on {host}")
        .chars()
        .take(32)
        .collect::<String>()
        .replace('_', "-");
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || " .-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// This computer's name (Python `platform.node()`).
fn host_name() -> String {
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(h) = std::env::var(var) {
            if !h.trim().is_empty() {
                return h.trim().to_owned();
            }
        }
    }
    std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

fn json_truthy(v: Option<&serde_json::Value>) -> bool {
    match v {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(serde_json::Value::Array(a)) => !a.is_empty(),
        Some(serde_json::Value::Object(o)) => !o.is_empty(),
    }
}

fn int(v: i64) -> Arg {
    Arg::Int(v)
}

/// What to do at start-up (from the CLI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Startup {
    /// `--demo`: StartDemo, connect on DemoReady.
    Demo,
    /// An address from the command line.
    Address(String),
    /// Reconnect to the radio used last time, if its address is valid.
    LastRadio,
}

/// Everything main.rs hands to the app. `iced::application` wants an `Fn` boot, so it is taken out of a
/// `Mutex<Option<Boot>>` once (see [`run`]).
pub struct Boot {
    pub worker: WorkerHandle,
    pub events: EventStream<WorkerEvent>,
    pub rx_audio: RxAudio,
    pub ipc: Option<(CommandServer, EventStream<IpcRequest>)>,
    pub settings: Settings,
    pub startup: Startup,
}

/// Dialogs / overlays drawn inside the window (iced has no modal windows here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    None,
    /// type a frequency (MHz, like the Python dialog)
    FrequencyEntry(String),
    /// pairing: code + device name
    Pair {
        code: String,
        name: String,
    },
    Settings,
    About,
    /// "Transmit this file?" confirmation
    ConfirmPlay,
    /// A message box with one OK button (Python `QMessageBox.warning`).
    Warning {
        title: String,
        text: String,
    },
}

/// The drop-down menus of the menu bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKind {
    View,
    Settings,
    Help,
}

/// Tabs of the settings dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    Connection,
    Display,
    Operating,
    Keyboard,
}

/// The hideable groups of the main window: (settings key, View-menu label).
pub const GROUPS: [(&str, &str); 6] = [
    ("band", "Band"),
    ("mode", "Mode"),
    ("receiver", "Receiver"),
    ("audio", "Audio"),
    ("recorder", "Recorder / playback"),
    ("transmit", "Transmit / PTT"),
];

#[derive(Debug, Clone)]
#[allow(dead_code)] // the Instant / window id payloads are part of the scaffold API
pub enum Message {
    // worker / ipc / time ------------------------------------------------------------------------
    Worker(WorkerEvent),
    Ipc(IpcRequest),
    /// 250 ms: clock, auto-unkey watchdog, playback progress, recorder limit, freq-target expiry, audio rate.
    Tick(Instant),
    /// 70 ms while transmitting: waterfall keeps scrolling.
    TxRowTick(Instant),
    WindowFocus(bool),
    WindowCloseRequested(iced::window::Id),
    WindowOpened(iced::window::Id),
    WindowResized(Size),
    WindowMoved(Point),
    Keyboard(iced::keyboard::Event),
    /// Left mouse button released anywhere (a held PTT button never stays keyed).
    MouseReleased,
    /// The hold-to-talk release debounce elapsed.
    PttReleaseTimer,

    // connection ---------------------------------------------------------------------------------
    AddressChanged(String),
    PickRadio(String),
    ToggleConnection,

    // tuning -------------------------------------------------------------------------------------
    Freq(FreqEvent),
    Spectrum(SpectrumEvent),
    TuneBy(i64),
    StepSelected(i64),
    PickBand(String),
    PickMode(String),
    PickFilter {
        lo: i64,
        hi: i64,
    },
    PickAgc(String),
    RitEnable(bool),
    RitOffset(i64),
    RitOffsetEdit(String),
    RitOffsetSubmit,
    Split(bool),
    Lock(bool),
    ZoomSelected(u32),

    // transmit -----------------------------------------------------------------------------------
    TxEnable(bool),
    /// PTT button pressed / released (hold to talk)
    PttPressed,
    PttReleased,
    PcMic(bool),
    DriveChanged(i64),
    DriveTick,
    DriveRelease,
    TxLimitChanged(u32),
    TxLimitEdit(String),
    TxLimitSubmit,

    // audio / recorder / playback ----------------------------------------------------------------
    Sound(bool),
    Volume(f32),
    Mute(bool),
    Record(bool),
    OpenRecFolder,
    ChoosePlayFile,
    PlayFileChosen(Option<PathBuf>),
    Play,
    PlayConfirmed,
    StopPlayback,
    PlayLevel(f32),

    // panel server -------------------------------------------------------------------------------
    PressKey(RadioKey),
    TuneAtu,
    OpenPair,
    RequestPairCode,
    PairCodeChanged(String),
    PairNameChanged(String),
    PairSubmit,
    ClearCw,

    // view / settings ----------------------------------------------------------------------------
    ToggleSpectrum(bool),
    ToggleLog(bool),
    ShowGroup {
        key: String,
        on: bool,
    },
    CwTuner(bool),
    ShowSpots(bool),
    ToggleFullscreen,
    SetTheme(String),
    WaterfallScheme(String),
    SpectrumScheme(String),
    SpotScheme(String),
    NoiseFloor {
        auto: bool,
        offset: f32,
        contrast: f32,
    },
    TraceFloor {
        auto: bool,
        offset: f32,
    },
    ResetDisplay,
    AutoMode(bool),
    PttKeyEnabled(bool),
    PttKeyChosen(String),
    /// "Change...": the next key press becomes the PTT key
    CapturePttKey,
    ChooseRecDir,
    RecDirChosen(Option<PathBuf>),
    OpenOverlay(Overlay),
    CloseOverlay,
    FrequencyEntryChanged(String),
    FrequencyEntrySubmit,
    OpenMenu(Option<MenuKind>),
    /// A menu entry: close the menu, then handle the inner message.
    MenuPick(Box<Message>),
    SettingsTab(SettingsTab),
    OpenUrl(String),
}

pub struct App {
    worker: WorkerHandle,
    events: EventStream<WorkerEvent>,
    ipc: Option<(CommandServer, EventStream<IpcRequest>)>,
    settings: Settings,
    /// where the settings are saved (`Settings::path()`; a temporary file in tests)
    settings_file: Option<PathBuf>,
    theme: Theme,
    iced_theme: iced::Theme,

    // radio
    state: Arc<RadioState>,
    info: Arc<PanelInfo>,
    tci_status: LinkStatus,
    panel_status: LinkStatus,
    /// TCI link connected (PTT guard)
    tci_up: bool,
    panel_up: bool,
    address: String,
    panel_url: Option<String>,
    /// the connect button reads "Disconnect" (connected, connecting or retrying)
    connected_wanted: bool,

    // tuning
    step: i64,
    zoom: u32,
    /// (hz, until)
    freq_target: Option<(i64, Instant)>,
    /// (band, wanted mode) last seen by auto mode; None right after connecting
    auto_key: Option<(Option<String>, Option<String>)>,
    auto_mode_on: bool,
    rit_edit: String,

    // transmit guards
    tx_enable: bool,
    ptt_on: bool,
    /// keyed by the IPC hotkey (focus loss does not unkey)
    ptt_external: bool,
    tx_since: Option<Instant>,
    tx_limit_s: u32,
    tx_limit_edit: String,
    pc_mic: bool,
    ptt_key_on: bool,
    ptt_key: String,
    ptt_key_note: String,
    capturing_ptt_key: bool,
    /// keyed by the hold-to-talk key
    space_ptt: bool,
    ptt_release_at: Option<Instant>,
    /// keyed by holding the PTT button
    ptt_mouse: bool,
    drive: i64,
    drive_sent: Option<i64>,
    drive_pending: bool,
    drive_local_at: Option<Instant>,
    /// The Power slider is held down (Python `isSliderDown()`): the radio's drive echo must not move it.
    drive_dragging: bool,
    drive_timer_until: Option<Instant>,
    focused: bool,

    // audio
    rx: RxAudio,
    mic: MicSource,
    audio_out_ok: bool,
    audio_in_ok: bool,
    sound_on: bool,
    recording: bool,
    rec_started_audio: bool,
    rec_time: String,
    rec_info: String,
    player: Option<Arc<FilePlayer>>,
    pending_player: Option<Arc<FilePlayer>>,
    play_audio: Option<AudioData>,
    play_path: Option<PathBuf>,
    play_level: f32,
    play_progress: Option<String>,

    // widgets
    freq: FrequencyDisplay,
    smeter: SMeter,
    tx_meter: TxMeter,
    spectrum: SpectrumView,
    cw_text: String,
    overlay: Overlay,
    menu: Option<MenuKind>,
    settings_tab: SettingsTab,
    fullscreen: bool,
    status_message: Option<(String, Instant)>,
    log: VecDeque<String>,
    show_log: bool,
    show_spots: bool,
    clock: String,
    nf: (bool, f32, f32),
    tr: (bool, f32),
    window_size: Option<Size>,
    window_pos: Option<Point>,
    closing: bool,
}

impl App {
    pub fn new(boot: Boot) -> (Self, Task<Message>) {
        let Boot {
            worker,
            events,
            rx_audio,
            ipc,
            settings,
            startup,
        } = boot;
        let theme = themes::by_name(&settings.choice("theme", themes::DEFAULT_THEME));
        let mut ptt_key = settings.choice("ptt_key", "Space");
        if !usable_ptt_key(&ptt_key) {
            ptt_key = "Space".to_owned();
        }
        let nf = noise_floor_settings(&settings);
        let tr = trace_floor_settings(&settings);
        let mut spectrum = SpectrumView::new(DEFAULT_ROWS);
        spectrum.set_zoom(1);
        spectrum.set_waterfall_scheme(&valid_choice(
            &settings,
            "waterfall_scheme",
            DEFAULT_WATERFALL,
            &spectrum_view::waterfall_scheme_names(),
        ));
        spectrum.set_spectrum_scheme(&valid_choice(
            &settings,
            "spectrum_scheme",
            DEFAULT_SPECTRUM,
            &spectrum_view::spectrum_scheme_names(),
        ));
        spectrum.set_noise_floor(nf.0, nf.1, nf.2);
        spectrum.set_trace_floor(tr.0, tr.1);
        spectrum.set_spot_scheme(&valid_choice(
            &settings,
            "spot_scheme",
            DEFAULT_SPOTS,
            &spectrum_view::spot_scheme_names(),
        ));
        spectrum.set_show_cw_tuner(settings.flag("cw_tuner", true));
        let mut app = App {
            worker,
            events,
            ipc,
            theme,
            iced_theme: theme.to_iced(),
            state: Arc::new(RadioState::default()),
            info: Arc::new(PanelInfo::default()),
            tci_status: LinkStatus::Disconnected(String::new()),
            panel_status: LinkStatus::Disconnected(String::new()),
            tci_up: false,
            panel_up: false,
            address: settings.radios.first().cloned().unwrap_or_default(),
            panel_url: None,
            connected_wanted: false,
            step: 500,
            zoom: 1,
            freq_target: None,
            auto_key: None,
            auto_mode_on: settings.flag("auto_mode", true),
            rit_edit: "0".to_owned(),
            tx_enable: false,
            ptt_on: false,
            ptt_external: false,
            tx_since: None,
            tx_limit_s: DEFAULT_TX_LIMIT_S,
            tx_limit_edit: DEFAULT_TX_LIMIT_S.to_string(),
            pc_mic: false,
            ptt_key_on: settings.flag("ptt_key", true),
            ptt_key,
            ptt_key_note: String::new(),
            capturing_ptt_key: false,
            space_ptt: false,
            ptt_release_at: None,
            ptt_mouse: false,
            drive: 0,
            drive_sent: None,
            drive_pending: false,
            drive_local_at: None,
            drive_dragging: false,
            drive_timer_until: None,
            focused: true,
            rx: rx_audio,
            mic: MicSource::new(),
            audio_out_ok: audio::output_available(),
            audio_in_ok: audio::input_available(),
            sound_on: false,
            recording: false,
            rec_started_audio: false,
            rec_time: "00:00".to_owned(),
            rec_info: String::new(),
            player: None,
            pending_player: None,
            play_audio: None,
            play_path: None,
            play_level: FilePlayer::DEFAULT_GAIN,
            play_progress: None,
            freq: FrequencyDisplay::new(theme),
            smeter: SMeter::new(theme),
            tx_meter: TxMeter::new(),
            spectrum,
            cw_text: String::new(),
            overlay: Overlay::None,
            menu: None,
            settings_tab: SettingsTab::default(),
            fullscreen: false,
            status_message: None,
            log: VecDeque::new(),
            show_log: false,
            show_spots: true,
            clock: utc_clock(),
            nf,
            tr,
            window_size: settings.window.map(|g| Size::new(g.width, g.height)),
            window_pos: settings.window.and_then(|g| Some(Point::new(g.x?, g.y?))),
            closing: false,
            settings_file: Settings::path(),
            settings,
        };
        match startup {
            Startup::Demo => app.worker.start_demo(),
            Startup::Address(address) => {
                app.address = address;
                app.toggle_connection();
            }
            Startup::LastRadio => {
                app.auto_connect_last();
            }
        }
        (app, Task::none())
    }

    pub fn title(&self) -> String {
        "X6100 TCI Remote".to_owned()
    }

    pub fn theme(&self) -> iced::Theme {
        self.iced_theme.clone()
    }

    fn save_settings(&self) {
        let Some(path) = &self.settings_file else {
            return;
        };
        if let Err(e) = self.settings.save_to(path) {
            tracing::warn!("cannot save the settings: {e}");
        }
    }

    fn show_message(&mut self, text: impl Into<String>, ms: u64) {
        self.status_message = Some((text.into(), Instant::now() + Duration::from_millis(ms)));
    }

    fn send(&self, name: &str, args: Vec<Arg>) {
        self.worker.send(name, args);
    }

    fn rate(&self) -> u32 {
        if self.state.audio_sample_rate > 0 {
            self.state.audio_sample_rate
        } else {
            audio::DEFAULT_RATE
        }
    }

    fn rec_dir(&self) -> PathBuf {
        PathBuf::from(
            self.settings
                .choice("rec_dir", &audiofile::default_rec_dir().to_string_lossy()),
        )
    }

    fn group_visible(&self, key: &str) -> bool {
        self.settings.flag(&format!("show_{key}"), true)
    }

    fn paired(&self) -> bool {
        self.info.role == "operate" || self.info.role == "admin"
    }

    /// Tune ATU makes the radio transmit a carrier: paired panel link plus 'Enable transmit controls'.
    fn atu_tune_enabled(&self) -> bool {
        self.panel_up && self.paired() && self.tx_enable && !self.ptt_on
    }

    /// The CW decoder box is shown only in CW modes (even when there is decoded text).
    fn show_cw_box(&self) -> bool {
        self.state.mode == "cw" || self.state.mode == "cwr"
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Worker(event) => return self.on_worker_event(event),
            Message::Ipc(request) => {
                let reply = self.remote_command(request.action);
                request.reply(reply);
            }
            Message::Tick(_) => self.tick(),
            Message::TxRowTick(_) => {
                if self.spectrum.is_transmitting() {
                    self.spectrum.tx_row();
                }
                self.tx_watchdog();
                self.play_tick();
            }
            Message::WindowFocus(focused) => {
                self.focused = focused;
                if !focused && self.ptt_on && !self.ptt_external {
                    self.space_ptt = false;
                    self.ptt_release_at = None;
                    self.ptt_mouse = false;
                    self.set_ptt(false, false, None); // never stay keyed after losing focus (button/key PTT)
                    self.show_message("Unkeyed: the window lost focus", 8000);
                }
            }
            Message::WindowOpened(id) => {
                if self.settings.window.is_none() {
                    // first run: 1060 x 900, but never bigger than the screen (Python: available size - 60 px)
                    return window::monitor_size(id).then(move |monitor| match monitor {
                        Some(m) => window::resize(id, first_run_size(Some(m))),
                        None => Task::none(),
                    });
                }
            }
            Message::WindowCloseRequested(_) => {
                self.shutdown();
                return iced::exit();
            }
            Message::WindowResized(size) => {
                if !self.fullscreen {
                    self.window_size = Some(size);
                }
            }
            Message::WindowMoved(p) => {
                if !self.fullscreen {
                    self.window_pos = Some(p);
                }
            }
            Message::Keyboard(event) => return self.on_key(event),
            Message::MouseReleased => {
                self.drive_dragging = false; // a left-button release always ends a slider drag
                self.release_ptt_button();
            }
            Message::PttReleaseTimer => {
                if self.ptt_release_at.is_some_and(|t| Instant::now() >= t) {
                    self.ptt_release_at = None;
                    self.space_ptt = false;
                    self.set_ptt(false, false, None);
                }
            }

            // connection ---------------------------------------------------------------------------------
            Message::AddressChanged(text) | Message::PickRadio(text) => self.address = text,
            Message::ToggleConnection => self.toggle_connection(),

            // tuning -------------------------------------------------------------------------------------
            Message::Freq(FreqEvent::Tune(delta)) => self.tune_by(delta),
            Message::Freq(FreqEvent::Entered) => {
                self.overlay =
                    Overlay::FrequencyEntry(format!("{:.6}", self.state.freq() as f64 / 1e6));
                return iced::widget::operation::focus(iced::widget::Id::new(FREQ_ENTRY_ID));
            }
            Message::Spectrum(SpectrumEvent::TuneTo(hz)) => self.tune_to(hz),
            Message::Spectrum(SpectrumEvent::Step(d)) => self.tune_by(i64::from(d) * self.step),
            Message::TuneBy(delta) => self.tune_by(delta),
            Message::StepSelected(hz) => self.step = hz,
            Message::PickBand(name) => self.pick_band(&name),
            Message::PickMode(mode) => self.send("modulation", vec![int(0), mode.into()]),
            Message::PickFilter { lo, hi } => {
                self.send("rx_filter_band", vec![int(0), int(lo), int(hi)])
            }
            Message::PickAgc(agc) => self.send("agc_mode", vec![int(0), agc.into()]),
            Message::RitEnable(on) => self.send("rit_enable", vec![int(0), on.into()]),
            Message::RitOffset(hz) => {
                let hz = hz.clamp(-9999, 9999);
                self.rit_edit = hz.to_string();
                self.send("rit_offset", vec![int(0), int(hz)]);
            }
            Message::RitOffsetEdit(text) => self.rit_edit = text,
            Message::RitOffsetSubmit => match self.rit_edit.trim().parse::<i64>() {
                Ok(hz) => return self.update(Message::RitOffset(hz)),
                Err(_) => self.rit_edit = self.state.rit_offset.to_string(),
            },
            Message::Split(on) => self.send("split_enable", vec![int(0), on.into()]),
            Message::Lock(on) => self.send("lock", vec![int(0), on.into()]),
            Message::ZoomSelected(zoom) => {
                self.zoom = if ZOOM_LEVELS.contains(&zoom) { zoom } else { 1 };
                self.spectrum.set_zoom(self.zoom);
            }

            // transmit -----------------------------------------------------------------------------------
            Message::TxEnable(on) => {
                self.tx_enable = on;
                if !on && self.ptt_on {
                    self.set_ptt(false, false, None);
                }
            }
            Message::PttPressed => {
                if self.tx_enable && !self.ptt_on {
                    self.set_ptt(true, false, None);
                    self.ptt_mouse = self.ptt_on;
                }
            }
            Message::PttReleased => self.release_ptt_button(),
            Message::PcMic(on) => self.pc_mic = on,
            Message::DriveChanged(value) => {
                if !self.tx_enable {
                    return Task::none(); // the slider is disabled without 'Enable transmit controls'
                }
                self.drive = value.clamp(0, 100);
                self.drive_dragging = true; // until DriveRelease
                let now = Instant::now();
                self.drive_local_at = Some(now);
                if self.drive_timer_until.is_some_and(|t| now < t) {
                    self.drive_pending = true; // sent when the timer fires
                } else {
                    self.drive_send();
                    self.drive_timer_until = Some(now + DRIVE_THROTTLE);
                    return sleep_then(DRIVE_THROTTLE, Message::DriveTick);
                }
            }
            Message::DriveTick => {
                if self.drive_pending {
                    self.drive_send();
                    self.drive_timer_until = Some(Instant::now() + DRIVE_THROTTLE);
                    return sleep_then(DRIVE_THROTTLE, Message::DriveTick);
                }
                self.drive_timer_until = None;
            }
            Message::DriveRelease => {
                self.drive_dragging = false;
                self.drive_timer_until = None;
                self.drive_send();
            }
            Message::TxLimitChanged(s) => {
                if self.tx_enable {
                    self.tx_limit_s = s.clamp(TX_LIMIT_RANGE.0, TX_LIMIT_RANGE.1);
                }
                self.tx_limit_edit = self.tx_limit_s.to_string();
            }
            Message::TxLimitEdit(text) => self.tx_limit_edit = text,
            Message::TxLimitSubmit => match self.tx_limit_edit.trim().parse::<u32>() {
                Ok(s) => return self.update(Message::TxLimitChanged(s)),
                Err(_) => self.tx_limit_edit = self.tx_limit_s.to_string(),
            },

            // audio / recorder / playback ----------------------------------------------------------------
            Message::Sound(on) => self.toggle_sound(on),
            Message::Volume(v) => self.rx.set_volume(v),
            Message::Mute(m) => self.rx.set_muted(m),
            Message::Record(on) => {
                if on {
                    self.start_record();
                } else {
                    self.stop_record("");
                }
            }
            Message::OpenRecFolder => {
                let d = self.rec_dir();
                if let Err(e) = std::fs::create_dir_all(&d) {
                    self.show_message(format!("Cannot create {}: {e}", d.display()), 8000);
                } else if let Err(e) = opener::open(&d) {
                    self.show_message(format!("Cannot open {}: {e}", d.display()), 8000);
                }
            }
            Message::ChoosePlayFile => {
                let start = PathBuf::from(
                    self.settings
                        .choice("play_dir", &self.rec_dir().to_string_lossy()),
                );
                return Task::perform(
                    async move {
                        rfd::AsyncFileDialog::new()
                            .set_title("Audio file to transmit")
                            .set_directory(start)
                            .add_filter("WAV audio", &["wav", "WAV"])
                            .pick_file()
                            .await
                            .map(|h| h.path().to_path_buf())
                    },
                    Message::PlayFileChosen,
                );
            }
            Message::PlayFileChosen(Some(path)) => {
                self.load_play_file(&path);
            }
            Message::PlayFileChosen(None) => {}
            Message::Play => self.play_file(),
            Message::PlayConfirmed => {
                self.overlay = Overlay::None;
                if let Some(player) = self.pending_player.take() {
                    self.start_playback(player);
                }
            }
            Message::StopPlayback => {
                if self.player.is_some() {
                    self.set_ptt(false, false, None);
                    self.show_message("Playback stopped", 5000);
                }
            }
            Message::PlayLevel(level) => {
                self.play_level = level.clamp(0.05, 1.0);
                if let Some(p) = &self.player {
                    p.set_gain(self.play_level); // it can be changed while the file plays
                }
            }

            // panel server -------------------------------------------------------------------------------
            Message::PressKey(key) => self.worker.press_key(key),
            Message::TuneAtu => {
                if self.atu_tune_enabled() {
                    self.show_message("ATU tuning: the radio is transmitting a carrier", 4000);
                    self.worker.submit(WorkerCommand::PressKey {
                        key: RadioKey::Atu,
                        hold: ATU_TUNE_HOLD,
                    });
                }
            }
            Message::OpenPair => {
                self.worker.request_pair_code(); // "pair?": the radio now shows a code on its own screen
                self.overlay = Overlay::Pair {
                    code: String::new(),
                    name: pair_name(&host_name()),
                };
                return iced::widget::operation::focus(iced::widget::Id::new(PAIR_CODE_ID));
            }
            Message::RequestPairCode => self.worker.request_pair_code(),
            Message::PairCodeChanged(c) => {
                if let Overlay::Pair { code, .. } = &mut self.overlay {
                    *code = c;
                }
            }
            Message::PairNameChanged(n) => {
                if let Overlay::Pair { name, .. } = &mut self.overlay {
                    *name = n;
                }
            }
            Message::PairSubmit => {
                if let Overlay::Pair { code, name } =
                    std::mem::replace(&mut self.overlay, Overlay::None)
                {
                    let code = code.trim().to_owned();
                    if !(code.len() == 6 && code.chars().all(|c| c.is_ascii_digit())) {
                        self.show_message("The pairing code is 6 digits", 5000);
                    } else {
                        let name: String = name
                            .chars()
                            .take(32)
                            .map(|c| {
                                if c.is_alphanumeric() || " .-".contains(c) {
                                    c
                                } else {
                                    '-'
                                }
                            })
                            .collect();
                        self.worker.pair_panel(&code, &name);
                    }
                }
            }
            Message::ClearCw => {
                // the decoder history lives in the worker's PanelInfo: empty it too or the old letters come back
                self.worker.clear_cw();
                Arc::make_mut(&mut self.info).cw_text.clear(); // and our snapshot, as Python's shared object
                self.cw_text.clear();
            }

            // view / settings ----------------------------------------------------------------------------
            Message::ToggleSpectrum(on) => {
                self.settings.show_spectrum = on;
                self.save_settings();
                if !on {
                    self.worker.disconnect_panel();
                } else if let (Some(url), true) = (self.panel_url.clone(), self.connected_wanted) {
                    self.worker.connect_panel(&url);
                }
            }
            Message::ToggleLog(on) => {
                // hidden, the log only stops taking new lines; the earlier ones are there when it is reopened
                self.show_log = on;
            }
            Message::ShowGroup { key, on } => {
                self.settings.set_flag(&format!("show_{key}"), on);
                self.save_settings();
            }
            Message::CwTuner(on) => {
                self.settings.set_flag("cw_tuner", on);
                self.save_settings();
                self.spectrum.set_show_cw_tuner(on);
            }
            Message::ShowSpots(on) => {
                self.show_spots = on;
                self.spectrum.set_show_spots(on);
            }
            Message::ToggleFullscreen => return self.toggle_fullscreen(),
            Message::SetTheme(name) => {
                self.theme = themes::by_name(&name);
                self.iced_theme = self.theme.to_iced();
                self.settings.set_choice("theme", self.theme.name);
                self.save_settings();
                self.freq.set_theme(self.theme);
                self.smeter.set_theme(self.theme);
            }
            Message::WaterfallScheme(name) => {
                self.settings.set_choice("waterfall_scheme", &name);
                self.save_settings();
                self.spectrum.set_waterfall_scheme(&name);
            }
            Message::SpectrumScheme(name) => {
                self.settings.set_choice("spectrum_scheme", &name);
                self.save_settings();
                self.spectrum.set_spectrum_scheme(&name);
            }
            Message::SpotScheme(name) => {
                self.settings.set_choice("spot_scheme", &name);
                self.save_settings();
                self.spectrum.set_spot_scheme(&name);
            }
            Message::NoiseFloor {
                auto,
                offset,
                contrast,
            } => {
                self.nf = (auto, offset, contrast);
                self.settings
                    .set_choice("nf_auto", if auto { "1" } else { "0" });
                self.settings.set_choice("nf_offset", &offset.to_string());
                self.settings
                    .set_choice("nf_contrast", &contrast.to_string());
                self.save_settings();
                self.spectrum.set_noise_floor(auto, offset, contrast);
            }
            Message::TraceFloor { auto, offset } => {
                self.tr = (auto, offset);
                self.settings
                    .set_choice("tr_auto", if auto { "1" } else { "0" });
                self.settings.set_choice("tr_offset", &offset.to_string());
                self.save_settings();
                self.spectrum.set_trace_floor(auto, offset);
            }
            Message::ResetDisplay => {
                let _ = self.update(Message::NoiseFloor {
                    auto: true,
                    offset: 0.0,
                    contrast: 1.0,
                });
                let _ = self.update(Message::TraceFloor {
                    auto: true,
                    offset: 0.0,
                });
            }
            Message::AutoMode(on) => {
                self.auto_mode_on = on;
                self.settings.set_flag("auto_mode", on);
                self.save_settings();
            }
            Message::PttKeyEnabled(on) => {
                self.ptt_key_on = on;
                self.capturing_ptt_key = false;
                self.settings.set_flag("ptt_key", on);
                self.save_settings();
                if !on && self.space_ptt {
                    self.ptt_release_at = None;
                    self.space_ptt = false;
                    self.set_ptt(false, false, None);
                }
            }
            Message::PttKeyChosen(name) => self.choose_ptt_key(&name),
            Message::CapturePttKey => {
                self.capturing_ptt_key = !self.capturing_ptt_key;
                if self.capturing_ptt_key {
                    self.ptt_key_note = "Press the key to use...".to_owned();
                }
            }
            Message::ChooseRecDir => {
                let start = self.rec_dir();
                return Task::perform(
                    async move {
                        rfd::AsyncFileDialog::new()
                            .set_title("Recordings folder")
                            .set_directory(start)
                            .pick_folder()
                            .await
                            .map(|h| h.path().to_path_buf())
                    },
                    Message::RecDirChosen,
                );
            }
            Message::RecDirChosen(Some(dir)) => {
                self.settings.set_choice("rec_dir", &dir.to_string_lossy());
                self.save_settings();
            }
            Message::RecDirChosen(None) => {}
            Message::OpenOverlay(overlay) => {
                self.overlay = overlay;
                self.capturing_ptt_key = false;
            }
            Message::CloseOverlay => {
                self.overlay = Overlay::None;
                self.pending_player = None;
                self.capturing_ptt_key = false;
            }
            Message::FrequencyEntryChanged(t) => {
                if let Overlay::FrequencyEntry(text) = &mut self.overlay {
                    *text = t;
                }
            }
            Message::FrequencyEntrySubmit => {
                if let Overlay::FrequencyEntry(text) =
                    std::mem::replace(&mut self.overlay, Overlay::None)
                {
                    if !text.trim().is_empty() {
                        match parse_mhz(&text) {
                            Some(hz) => {
                                self.freq_target = Some((hz, Instant::now() + FREQ_TARGET_HOLD));
                                self.send("vfo", vec![int(0), int(0), int(hz)]);
                            }
                            None => self.show_message(format!("Not a frequency: {text}"), 4000),
                        }
                    }
                }
            }
            Message::OpenMenu(menu) => self.menu = menu,
            Message::MenuPick(inner) => {
                self.menu = None;
                return self.update(*inner);
            }
            Message::SettingsTab(tab) => {
                self.settings_tab = tab;
                self.capturing_ptt_key = false;
            }
            Message::OpenUrl(url) => {
                if let Err(e) = opener::open_browser(&url) {
                    self.show_message(format!("Cannot open {url}: {e}"), 6000);
                }
            }
        }
        Task::none()
    }

    /// Worker events, IPC requests, keyboard, window focus/close, 250 ms tick, 70 ms TX tick while keyed.
    pub fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            self.events.subscription().map(Message::Worker),
            iced::time::every(Duration::from_millis(250)).map(Message::Tick),
            event::listen_with(runtime_event),
        ];
        if let Some((_, requests)) = &self.ipc {
            subs.push(requests.subscription().map(Message::Ipc));
        }
        if self.ptt_on || self.state.trx || self.spectrum.is_transmitting() || self.tx_meter.visible
        {
            subs.push(iced::time::every(Duration::from_millis(TX_ROW_MS)).map(Message::TxRowTick));
        }
        Subscription::batch(subs)
    }

    fn tick(&mut self) {
        let now = Instant::now();
        self.clock = utc_clock();
        self.tx_watchdog();
        self.play_tick();
        self.poll_recorder();
        if self.freq_target.is_some_and(|(_, until)| now >= until) {
            self.freq_target = None;
            self.refresh("vfo");
        }
        if self.sound_on {
            self.rx.follow_rate();
        }
        if self
            .status_message
            .as_ref()
            .is_some_and(|(_, until)| now >= *until)
        {
            self.status_message = None;
        }
    }

    // keyboard / focus ----------------------------------------------------------------------------

    fn on_key(&mut self, event: keyboard::Event) -> Task<Message> {
        match event {
            keyboard::Event::KeyPressed {
                key,
                modifiers,
                repeat,
                ..
            } => {
                if self.capturing_ptt_key {
                    if let Some(name) = key_name(&key) {
                        if modifiers.control()
                            || modifiers.alt()
                            || modifiers.logo()
                            || modifiers.shift()
                            || !usable_ptt_key(&name)
                        {
                            if !MODIFIER_KEYS.contains(&name.as_str()) {
                                self.capturing_ptt_key = false;
                                self.ptt_key_note = "That key cannot be used. Pick one without Ctrl/Alt/Meta that is \
                                                     not an arrow, Esc, F11 or Tab."
                                    .to_owned();
                            }
                        } else {
                            self.choose_ptt_key(&name);
                        }
                    }
                    return Task::none();
                }
                let name = key_name(&key);
                let plain = !(modifiers.control() || modifiers.alt() || modifiers.logo());
                if self.ptt_key_on && plain && name.as_deref() == Some(self.ptt_key.as_str()) {
                    if self.overlay != Overlay::None || self.menu.is_some() {
                        return Task::none(); // a dialog is in front
                    }
                    if self.ptt_release_at.is_some() {
                        self.ptt_release_at = None; // a repeat, not a real release: stay keyed
                    } else if !repeat && !self.space_ptt {
                        self.space_ptt = true;
                        self.set_ptt(true, false, None);
                        if !self.ptt_on {
                            self.space_ptt = false; // refused (transmit not enabled / no radio)
                        }
                    }
                    return Task::none();
                }
                match key {
                    Key::Named(Named::Escape) => {
                        if self.menu.is_some() {
                            self.menu = None;
                        } else if self.overlay != Overlay::None {
                            return self.update(Message::CloseOverlay);
                        } else if self.fullscreen {
                            return self.toggle_fullscreen();
                        }
                    }
                    Key::Named(Named::F11) => return self.toggle_fullscreen(),
                    Key::Named(n @ (Named::ArrowLeft | Named::ArrowRight))
                        if self.overlay == Overlay::None && self.menu.is_none() =>
                    {
                        let mult = if modifiers.shift() { 10 } else { 1 };
                        let dir = if n == Named::ArrowRight { 1 } else { -1 };
                        self.tune_by(dir * self.step * mult);
                    }
                    _ => {}
                }
            }
            keyboard::Event::KeyReleased { key, .. } => {
                // always honour the release of a held key; not at once: some systems send release+press on repeat
                if self.space_ptt && key_name(&key).as_deref() == Some(self.ptt_key.as_str()) {
                    self.ptt_release_at = Some(Instant::now() + PTT_RELEASE_DEBOUNCE);
                    return sleep_then(PTT_RELEASE_DEBOUNCE, Message::PttReleaseTimer);
                }
            }
            keyboard::Event::ModifiersChanged(_) => {}
        }
        Task::none()
    }

    fn choose_ptt_key(&mut self, name: &str) {
        self.capturing_ptt_key = false;
        if !usable_ptt_key(name) {
            self.ptt_key_note =
                "That key cannot be used. Pick one without Ctrl/Alt/Meta that is not an arrow, Esc, F11 or Tab."
                    .to_owned();
            return;
        }
        if self.space_ptt {
            self.ptt_release_at = None;
            self.space_ptt = false;
            self.set_ptt(false, false, None);
        }
        self.ptt_key = name.to_owned();
        self.settings.set_choice("ptt_key", name);
        self.save_settings();
        self.ptt_key_note = format!("PTT key: {name}");
    }

    fn release_ptt_button(&mut self) {
        if self.ptt_mouse {
            self.ptt_mouse = false;
            self.set_ptt(false, false, None);
        }
    }

    fn toggle_fullscreen(&mut self) -> Task<Message> {
        self.fullscreen = !self.fullscreen;
        let mode = if self.fullscreen {
            window::Mode::Fullscreen
        } else {
            window::Mode::Windowed
        };
        window::latest().and_then(move |id| window::set_mode(id, mode))
    }

    // transmit (the guards) -----------------------------------------------------------------------

    /// Key or unkey. `source` (file player) is sent instead of the microphone. Refused (no-op) when keying
    /// without tx_enable or without the TCI link. `external`: keyed by IPC.
    pub fn set_ptt(&mut self, on: bool, external: bool, source: Option<Arc<FilePlayer>>) {
        if on && (!self.tx_enable || !self.tci_up) {
            return;
        }
        if on == self.ptt_on {
            return;
        }
        self.ptt_on = on;
        self.ptt_external = on && external;
        let use_pc_mic = self.pc_mic && on && source.is_none();
        if let (true, Some(src)) = (on, &source) {
            let src: Arc<dyn TxSource> = src.clone();
            self.worker.set_tx_source(Some(src));
        } else if on && use_pc_mic {
            let rate = self.rate();
            if !self.mic.start(rate) {
                self.show_message("Microphone unavailable", 5000);
                self.ptt_on = false;
                self.ptt_external = false;
                return;
            }
            self.worker.set_tx_source(Some(self.mic.tx_source()));
        }
        self.worker.set_ptt(on, use_pc_mic || source.is_some());
        if on {
            self.tx_since = Some(Instant::now());
        } else {
            self.tx_since = None;
            self.ptt_mouse = false;
            self.mic.stop();
            self.worker.set_tx_source(None);
            if self.player.is_some() {
                self.end_playback();
            }
        }
    }

    /// IPC: same guards as the PTT button; returns the reply line ("ok: transmitting", "ok: receive",
    /// "refused: ...", "error: could not start transmit").
    pub fn remote_command(&mut self, action: PttAction) -> String {
        if action == PttAction::Off {
            self.set_ptt(false, false, None);
            return "ok: receive".to_owned();
        }
        if !self.tx_enable {
            return "refused: 'Enable transmit controls' is not ticked in the app".to_owned();
        }
        if !self.tci_up || !self.state.ready {
            return "refused: not connected to the radio".to_owned();
        }
        let want = if action == PttAction::Toggle {
            !self.ptt_on
        } else {
            true
        };
        if want != self.ptt_on {
            self.set_ptt(want, true, None);
            self.show_message(
                format!("PTT {} by hotkey", if want { "ON" } else { "off" }),
                4000,
            );
        }
        if want && !self.ptt_on {
            return "error: could not start transmit".to_owned();
        }
        if self.ptt_on {
            "ok: transmitting"
        } else {
            "ok: receive"
        }
        .to_owned()
    }

    /// Unkey when the transmit time limit is reached.
    fn tx_watchdog(&mut self) {
        if self.ptt_on
            && self
                .tx_since
                .is_some_and(|t| t.elapsed() > Duration::from_secs(u64::from(self.tx_limit_s)))
        {
            self.space_ptt = false;
            self.set_ptt(false, false, None);
            self.show_message("Auto-unkeyed: transmit time limit reached", 8000);
        }
    }

    fn drive_send(&mut self) {
        if Some(self.drive) != self.drive_sent && self.tci_up {
            self.drive_sent = Some(self.drive);
            self.send("drive", vec![int(0), int(self.drive)]);
        }
        self.drive_pending = false;
    }

    // tuning ----------------------------------------------------------------------------------------

    pub fn tune_by(&mut self, delta: i64) {
        if self.state.lock || !self.tci_up {
            return;
        }
        let (lo, hi) = self.state.vfo_limits;
        let base = self
            .freq_target
            .map(|t| t.0)
            .unwrap_or_else(|| self.state.freq());
        let mut new = base + delta;
        if hi != 0 {
            new = new.clamp(lo, hi.max(lo));
        }
        self.freq_target = Some((new, Instant::now() + FREQ_TARGET_HOLD));
        self.freq.set_freq(new);
        self.send("vfo", vec![int(0), int(0), int(new)]);
    }

    pub fn tune_to(&mut self, hz: i64) {
        let base = self
            .freq_target
            .map(|t| t.0)
            .unwrap_or_else(|| self.state.freq());
        self.tune_by(hz - base);
    }

    fn pick_band(&mut self, name: &str) {
        let Some(band) = BANDS.iter().find(|b| b.0 == name) else {
            return;
        };
        let (hz, mode) = match self.settings.band_memory.get(name) {
            Some(m) => (m.hz, m.mode.clone()),
            None => (band.3, band.4.to_owned()),
        };
        if !self.auto_mode_on {
            // with automatic mode the new frequency decides the mode
            self.send("modulation", vec![int(0), mode.into()]);
        }
        self.send("vfo", vec![int(0), int(0), int(hz)]);
    }

    fn update_band(&mut self, hz: i64) {
        if let Some(band) = Self::band_of(hz) {
            if !self.state.mode.is_empty() {
                let mem = BandMemory {
                    hz,
                    mode: self.state.mode.clone(),
                };
                self.settings.band_memory.insert(band.0.to_owned(), mem);
            }
        }
    }

    /// Switch mode when the frequency moves into another band/segment (automode rules); never while
    /// transmitting, locked, or on the first look after connecting.
    fn auto_mode(&mut self, hz: i64, apply: bool) {
        if hz == 0 {
            return;
        }
        let band = Self::band_of(hz);
        let wanted = automode::desired_mode(hz, band.is_some(), &self.info.plan);
        let key = (band.map(|b| b.0.to_owned()), wanted.map(str::to_owned));
        let first = self.auto_key.is_none();
        let changed = self.auto_key.as_ref() != Some(&key);
        self.auto_key = Some(key);
        let st = &self.state;
        if !apply
            || first
            || !changed
            || !self.auto_mode_on
            || st.lock
            || self.ptt_on
            || st.trx
            || !self.tci_up
        {
            return;
        }
        if automode::needs_change(&st.mode, wanted) {
            let wanted = wanted.unwrap_or_default();
            self.show_message(
                format!(
                    "Mode set to {} for this part of the band",
                    mode_label(wanted)
                ),
                5000,
            );
            self.send("modulation", vec![int(0), wanted.into()]);
        }
    }

    /// Passband overlay + tuner at `target_hz(mode, info.cw_pitch())`.
    fn apply_cw_tuner(&mut self, mode: &str, bandwidth_hz: i64) {
        let target = target_hz(mode, self.info.cw_pitch() as f64);
        let half = bandwidth_hz as f64 / 2.0;
        self.spectrum
            .set_passband((target - half) as i64, (target + half) as i64);
        self.spectrum.set_cw_tuner(Some(bandwidth_hz), target);
    }

    /// Filter presets (label, lo, hi) for a mode. The CW presets are centred on the default CW pitch, as in the
    /// Python app (they are fixed filter settings, not the tuning target, which follows the radio's `kt`).
    pub fn filter_presets(mode: &str) -> Vec<(String, i64, i64)> {
        match mode {
            "lsb" | "digl" => [1800, 2400, 2700, 3000]
                .iter()
                .map(|&w| (format!("{:.1}k", w as f64 / 1000.0), -(w + 50), -50))
                .collect(),
            "usb" | "digu" => [1800, 2400, 2700, 3000]
                .iter()
                .map(|&w| (format!("{:.1}k", w as f64 / 1000.0), 50, w + 50))
                .collect(),
            "cw" | "cwr" => [200, 500, 1000, 2000]
                .iter()
                .map(|&w| {
                    (
                        w.to_string(),
                        DEFAULT_CW_PITCH - w / 2,
                        DEFAULT_CW_PITCH + w / 2,
                    )
                })
                .collect(),
            _ => [4000, 6000, 9000, 12000]
                .iter()
                .map(|&w| (format!("{}k", fmt_g(w as f64 / 1000.0)), -w / 2, w / 2))
                .collect(),
        }
    }

    /// The BANDS entry containing `hz`.
    pub fn band_of(hz: i64) -> Option<&'static (&'static str, i64, i64, i64, &'static str)> {
        BANDS.iter().find(|b| b.1 <= hz && hz <= b.2)
    }

    /// State -> widgets for one changed field ("" = everything). Python `MainWindow.refresh`.
    fn refresh(&mut self, what: &str) {
        let all = what.is_empty();
        let st = Arc::clone(&self.state);
        if all || what == "vfo" {
            let hz = self.freq_target.map(|t| t.0).unwrap_or_else(|| st.freq());
            self.freq.set_freq(hz);
            self.update_band(st.freq());
            self.auto_mode(st.freq(), true);
            if self.freq_target.is_some_and(|t| t.0 == st.freq()) {
                self.freq_target = None;
            }
        }
        if all || what == "lock" {
            self.freq.set_locked(st.lock);
        }
        if all || what == "smeter" {
            self.smeter.set_dbm(st.smeter_dbm);
        }
        if all || matches!(what, "mode" | "filter" | "ready") {
            let bw = (st.filter_hi - st.filter_lo).abs();
            if st.mode == "cw" || st.mode == "cwr" {
                // the radio's CW filter is defined around the pitch; draw it centred where the tuned signal sits
                // and switch the CW tuner bars on
                self.apply_cw_tuner(&st.mode, bw);
            } else {
                let (mut lo, mut hi) = (st.filter_lo, st.filter_hi);
                if DOUBLE_SIDEBAND_MODES.contains(&st.mode.as_str()) {
                    // the carrier is in the middle: the radio reports one sideband's width, so show both sides
                    let m = lo.abs().max(hi.abs());
                    (lo, hi) = (-m, m);
                }
                self.spectrum.set_passband(lo, hi);
                self.spectrum.set_cw_tuner(None, 0.0);
            }
        }
        if all || matches!(what, "rit_enable" | "rit_offset") {
            self.rit_edit = st.rit_offset.to_string();
        }
        if (all || what == "drive")
            && !self.drive_dragging
            && self
                .drive_local_at
                .is_none_or(|t| t.elapsed() > DRIVE_LOCAL_HOLD)
        {
            self.drive = st.drive;
            self.drive_sent = Some(st.drive);
        }
        if all || what == "trx" {
            self.spectrum.set_transmitting(st.trx);
            if st.trx && !self.tx_meter.visible {
                self.tx_meter.begin();
                self.tx_meter_update();
            } else if !st.trx {
                self.tx_meter.end();
                if self.ptt_on
                    && self
                        .tx_since
                        .is_some_and(|t| t.elapsed() > RADIO_UNKEY_GRACE)
                {
                    self.space_ptt = false; // the radio stopped transmitting on its own: show it
                    self.set_ptt(false, false, None);
                    self.show_message(
                        "The radio ended the transmission (release the key and press again)",
                        8000,
                    );
                }
            }
        }
    }

    fn tx_meter_update(&mut self) {
        let i = &self.info;
        let (p, s, a) = (i.tx_power, i.tx_swr, i.tx_alc);
        self.tx_meter.update_values(p, s, a);
    }

    // audio ---------------------------------------------------------------------------------------------

    fn toggle_sound(&mut self, on: bool) {
        if on {
            let rate = self.rate();
            if !self.rx.start(rate) {
                self.sound_on = false;
                self.show_message("No audio output available", 5000);
                return;
            }
            self.sound_on = true;
            self.rec_started_audio = false; // the user wants the stream now; REC no longer owns it
            self.worker.set_audio(true);
        } else {
            self.rx.stop();
            self.sound_on = false;
            if self.recording {
                self.rec_started_audio = true; // keep the stream on for the recording; REC turns it off later
                return;
            }
            self.worker.set_audio(false);
        }
    }

    fn start_record(&mut self) {
        if !self.tci_up {
            self.show_message("Connect to the radio first", 5000);
            return;
        }
        let dir = self.rec_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.show_message(format!("Recording stopped: {e}"), 8000);
            return;
        }
        self.recording = true;
        self.rec_time = "00:00".to_owned();
        self.rec_info = "recording...".to_owned();
        self.rx.feed().set_tuning(self.state.freq(), &self.state.mode);
        // the file opens (and gets its time/frequency/mode name) with the first audio block
        self.rx.feed().arm_recording(dir);
        if !self.sound_on {
            // recording does not need the speaker, only the audio stream
            self.rec_started_audio = true;
            self.worker.set_audio(true);
        }
    }

    fn poll_recorder(&mut self) {
        if let Some(stopped) = self.rx.feed().take_stopped() {
            self.finish_record(stopped.done, &stopped.message);
            return;
        }
        if !self.recording {
            return;
        }
        if let Some(secs) = self.rx.feed().recording_seconds() {
            let sec = secs as u64;
            self.rec_time = format!("{:02}:{:02}", sec / 60, sec % 60);
        }
        if let Some(name) = self
            .rx
            .feed()
            .recording_path()
            .as_deref()
            .and_then(Path::file_name)
        {
            self.rec_info = name.to_string_lossy().into_owned();
        }
    }

    fn stop_record(&mut self, message: &str) {
        let done = self.rx.feed().stop_recording();
        self.finish_record(done, message);
    }

    fn finish_record(&mut self, done: Option<audio::RecordingDone>, message: &str) {
        self.recording = false;
        match done {
            Some(d) => {
                let size = std::fs::metadata(&d.path)
                    .map(|m| m.len() as f64 / 1e6)
                    .unwrap_or(0.0);
                self.rec_info = d
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let text = if message.is_empty() {
                    format!(
                        "Saved {} ({:.0} s, {:.1} MB)",
                        d.path.display(),
                        d.seconds,
                        size
                    )
                } else {
                    message.to_owned()
                };
                self.show_message(text, 10000);
            }
            None => {
                self.rec_info.clear();
                if !message.is_empty() {
                    self.show_message(message, 8000);
                }
            }
        }
        if self.rec_started_audio {
            self.rec_started_audio = false;
            if !self.sound_on {
                self.worker.set_audio(false);
            }
        }
    }

    fn load_play_file(&mut self, path: &Path) -> bool {
        match audiofile::read_audio(path) {
            Ok(audio) => {
                self.play_audio = Some(audio);
                self.play_path = Some(path.to_owned());
                if let Some(dir) = path.parent() {
                    self.settings.set_choice("play_dir", &dir.to_string_lossy());
                    self.save_settings();
                }
                true
            }
            Err(e) => {
                self.overlay = Overlay::Warning {
                    title: "Audio file".to_owned(),
                    text: format!("Cannot use {}:\n{e}", path.display()),
                };
                false
            }
        }
    }

    fn play_name(&self) -> String {
        if let Some(p) = &self.play_progress {
            return p.clone();
        }
        match (&self.play_audio, &self.play_path) {
            (Some(a), Some(p)) => {
                let secs = a.frames() as f64 / f64::from(a.rate.max(1));
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!(
                    "{name}  ({}:{:02})",
                    (secs / 60.0) as u64,
                    (secs % 60.0) as u64
                )
            }
            _ => "No file selected".to_owned(),
        }
    }

    fn play_ready(&self) -> bool {
        self.play_audio.is_some() && self.tx_enable && self.tci_up && !self.ptt_on
    }

    /// Transmit the chosen file. Same guards as the PTT button, plus a confirmation, because it goes on air.
    fn play_file(&mut self) {
        if self.ptt_on || self.player.is_some() {
            return;
        }
        if !self.tx_enable || !self.tci_up {
            self.show_message("Tick 'Enable transmit controls' and connect first", 5000);
            return;
        }
        let Some(audio) = &self.play_audio else {
            self.show_message("Choose an audio file first", 5000);
            return;
        };
        let player = FilePlayer::new(audio, self.play_level, self.rate());
        if player.seconds() > f64::from(self.tx_limit_s) {
            self.overlay = Overlay::Warning {
                title: "Transmit file".to_owned(),
                text: format!(
                    "The file is {:.0} s long but 'Auto-unkey after' is {} s.\nRaise that limit or choose a shorter \
                     file.",
                    player.seconds(),
                    self.tx_limit_s
                ),
            };
            return;
        }
        self.pending_player = Some(Arc::new(player));
        self.overlay = Overlay::ConfirmPlay;
    }

    fn start_playback(&mut self, player: Arc<FilePlayer>) {
        if self.ptt_on || self.player.is_some() {
            return;
        }
        self.player = Some(Arc::clone(&player));
        self.set_ptt(true, false, Some(player));
        if !self.ptt_on {
            self.player = None; // refused
        }
    }

    fn end_playback(&mut self) {
        self.player = None;
        self.play_progress = None;
    }

    fn play_tick(&mut self) {
        let Some(p) = self.player.clone() else { return };
        if !self.tci_up || !self.ptt_on {
            self.set_ptt(false, false, None);
            self.end_playback();
            return;
        }
        if p.done() {
            self.set_ptt(false, false, None);
            self.show_message("Playback finished", 5000);
            return;
        }
        self.play_progress = Some(format!(
            "Transmitting  {:.1} / {:.1} s",
            p.position_s(),
            p.seconds()
        ));
    }

    // connection ------------------------------------------------------------------------------------

    /// At start-up: connect to the radio used last time, if it was saved and its address is valid.
    pub fn auto_connect_last(&mut self) -> bool {
        let Some(last) = self.settings.radios.first().cloned() else {
            return false;
        };
        if !settings::valid_radio_address(&last) {
            return false;
        }
        self.address = last;
        self.toggle_connection();
        true
    }

    fn toggle_connection(&mut self) {
        if self.connected_wanted {
            self.worker.disconnect_from();
            return;
        }
        let text = self.address.trim().to_owned();
        if text.is_empty() {
            self.show_message("Enter the radio's address first", 4000);
            return;
        }
        self.settings.remember_radio(&text);
        self.save_settings();
        let url = settings::parse_target(&text);
        self.connect_to(&url, None);
    }

    pub fn connect_to(&mut self, url: &str, panel_url: Option<&str>) {
        self.connected_wanted = true;
        let panel = panel_url
            .map(str::to_owned)
            .unwrap_or_else(|| settings::panel_url_for(url, settings::PANEL_PORT));
        self.worker
            .set_panel_token(&self.settings.panel_token(&panel));
        self.panel_url = Some(panel.clone());
        self.auto_key = None;
        self.worker.connect_to(url);
        if self.settings.show_spectrum {
            self.spectrum.clear();
            self.spectrum.set_plan(Vec::new());
            self.spectrum.set_spots(Vec::new());
            self.cw_text.clear();
            self.info = Arc::new(PanelInfo::default()); // never show another radio's status
            self.spectrum.set_message("Waiting for spectrum...");
            self.worker.connect_panel(&panel);
        }
    }

    fn on_worker_event(&mut self, event: WorkerEvent) -> Task<Message> {
        match event {
            WorkerEvent::Status(status) => self.on_status(status),
            WorkerEvent::Changed { field, state } => {
                self.rx.feed().set_tuning(state.freq(), &state.mode);
                self.state = state;
                self.refresh(field.as_str());
            }
            WorkerEvent::Raw(line) => {
                if self.show_log {
                    self.log.push_back(line);
                    while self.log.len() > LOG_MAX {
                        self.log.pop_front();
                    }
                }
            }
            WorkerEvent::Spectrum(frame) => {
                if self.settings.show_spectrum {
                    self.spectrum.push(frame);
                }
            }
            WorkerEvent::PanelInfo { kind, info } => {
                self.info = info;
                self.on_panel_info(kind);
            }
            WorkerEvent::PanelStatus(status) => self.on_panel_status(status),
            WorkerEvent::PanelNotice(text) => self.show_message(text, 8000),
            WorkerEvent::PanelPaired { role, key } => self.on_paired(&role, &key),
            WorkerEvent::DemoReady { tci_url, panel_url } => {
                let host = tci_url
                    .split("://")
                    .nth(1)
                    .unwrap_or(&tci_url)
                    .trim_end_matches('/')
                    .to_owned();
                self.address = host;
                self.connect_to(&tci_url, Some(&panel_url));
            }
            WorkerEvent::DemoFailed(reason) => {
                self.show_message(format!("Demo radio failed: {reason}"), 10000)
            }
        }
        Task::none()
    }

    fn on_status(&mut self, status: LinkStatus) {
        self.tci_up = status == LinkStatus::Connected;
        if let LinkStatus::Disconnected(detail) = &status {
            if self.recording {
                self.stop_record("Recording stopped: disconnected from the radio");
            }
            self.connected_wanted = !detail.is_empty(); // retrying: the button cancels it
        } else {
            self.connected_wanted = true;
        }
        if !self.tci_up && self.ptt_on {
            // the link is gone (the worker unkeys on disconnect); do not keep showing a keyed PTT
            self.set_ptt(false, false, None);
        }
        let connected = status == LinkStatus::Connected;
        self.tci_status = status;
        if connected {
            // a new session starts from a fresh RadioState (Python `self.state = c.state`); the radio's values
            // follow in `Changed` events. Refreshing from the previous session's snapshot would make auto mode
            // take the old frequency as its first look and then switch the mode by itself.
            self.state = Arc::new(RadioState::default());
            self.refresh("");
        }
    }

    fn on_panel_status(&mut self, status: LinkStatus) {
        self.panel_up = status == LinkStatus::Connected;
        match &status {
            LinkStatus::Connected => self.spectrum.set_message("Waiting for spectrum..."),
            LinkStatus::Connecting(_) => self
                .spectrum
                .set_message("Connecting to the spectrum feed..."),
            LinkStatus::Disconnected(detail) => {
                let text = if detail.is_empty() {
                    "No spectrum".to_owned()
                } else {
                    format!("No spectrum - {detail}")
                        .trim_matches(|c| c == ' ' || c == '-')
                        .to_owned()
                };
                self.spectrum.set_message(&text);
            }
        }
        self.panel_status = status;
    }

    fn on_panel_info(&mut self, kind: InfoKind) {
        match kind {
            InfoKind::Plan => {
                self.spectrum.set_plan(self.info.plan.clone());
                // the plan refines the rule; only note where we are
                let hz = self.state.freq();
                self.auto_mode(hz, false);
            }
            InfoKind::Spots => self.spectrum.set_spots(self.info.spots.clone()),
            InfoKind::State => {
                let st = Arc::clone(&self.state);
                if st.mode == "cw" || st.mode == "cwr" {
                    self.apply_cw_tuner(&st.mode, (st.filter_hi - st.filter_lo).abs());
                    // the pitch may have changed
                }
            }
            InfoKind::TxMeter => {
                if self.tx_meter.visible {
                    self.tx_meter_update();
                }
            }
            InfoKind::Cw => {
                let lines: Vec<&str> = self.info.cw_text.lines().collect();
                let start = lines.len().saturating_sub(CW_VIEW_MAX_LINES);
                self.cw_text = lines[start..].join("\n");
            }
            _ => {}
        }
    }

    fn on_paired(&mut self, role: &str, key: &str) {
        if key.is_empty() {
            self.show_message(
                format!(
                    "The radio accepted the pairing ({role}) but I found no key in its reply, so it will not survive \
                     a restart."
                ),
                10000,
            );
            return;
        }
        let url = self.panel_url.clone().unwrap_or_default();
        self.settings.set_panel_token(&url, key);
        self.save_settings();
        self.worker.set_panel_token(key);
        self.show_message(
            format!("Paired as {role}. The key is saved for this radio."),
            8000,
        );
    }

    /// Release everything before exit (unkey, recorder, settings, worker shutdown).
    fn shutdown(&mut self) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.space_ptt = false;
        self.set_ptt(false, false, None);
        if self.recording {
            self.stop_record("");
        }
        if let Some((server, _)) = self.ipc.take() {
            server.stop();
        }
        if let Some(size) = self.window_size {
            self.settings.window = Some(WindowGeometry {
                width: size.width,
                height: size.height,
                x: self.window_pos.map(|p| p.x),
                y: self.window_pos.map(|p| p.y),
            });
        }
        self.save_settings(); // band memory, window geometry
        self.rx.stop();
        self.mic.stop();
        self.worker.shutdown(); // trx:0,false first
    }

    // view ----------------------------------------------------------------------------------------------

    pub fn view(&self) -> Element<'_, Message> {
        let t = self.theme;
        let mut body: Vec<Element<'_, Message>> = vec![self.vfo_row(), self.info_row()];
        if let Some(strip) = self.status_strip() {
            body.push(strip);
        }
        let spectrum_shown = self.settings.show_spectrum;
        if spectrum_shown {
            let mut layers = stack![self.spectrum.view().map(Message::Spectrum)]
                .width(Length::Fill)
                .height(Length::Fill);
            if self.tx_meter.visible {
                layers = layers.push(
                    container(self.tx_meter.view(&t))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .align_x(Horizontal::Right)
                        .align_y(Vertical::Bottom)
                        .padding(14),
                );
            }
            body.push(layers.into());
        }
        if self.show_cw_box() {
            body.push(self.cw_box());
        }
        body.push(self.smeter.view());
        if self.group_visible("band") {
            body.push(self.band_group());
        }
        if self.group_visible("mode") {
            body.push(self.mode_group());
        }
        if self.group_visible("receiver") {
            body.push(self.receiver_group());
        }
        if self.group_visible("audio") {
            body.push(self.audio_group());
        }
        if self.group_visible("recorder") {
            body.push(self.recorder_group());
        }
        if self.group_visible("transmit") {
            body.push(self.transmit_group());
        }
        if self.show_log {
            body.push(self.log_view());
        }
        if !spectrum_shown {
            body.push(space::vertical().into());
        }
        let mut main = Column::with_children(body)
            .spacing(4)
            .padding([6, 8])
            .height(Length::Fill);
        if !spectrum_shown && self.tx_meter.visible {
            // without the spectrum the TX meter sits in the bottom right corner of the window
            main = main.push(
                container(self.tx_meter.view(&t))
                    .width(Length::Fill)
                    .align_x(Horizontal::Right),
            );
        }
        let page = column![self.menu_bar(), main, self.status_bar()].height(Length::Fill);
        let mut layers = stack![container(page)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_| {
                container::Style {
                    background: Some(t.bg.into()),
                    text_color: Some(t.text),
                    ..Default::default()
                }
            })];
        if let Some(menu) = self.menu {
            layers = layers.push(self.menu_dropdown(menu));
        }
        if self.overlay != Overlay::None {
            layers = layers.push(self.dialog());
        }
        layers.width(Length::Fill).height(Length::Fill).into()
    }

    // small builders

    fn btn<'a>(
        &self,
        label: impl Into<String>,
        kind: ButtonKind,
        msg: Option<Message>,
    ) -> Element<'a, Message> {
        let t = self.theme;
        button(text(label.into()).size(13).align_x(Horizontal::Center))
            .padding([6, 10])
            .on_press_maybe(msg)
            .style(move |_, status| t.button_style(kind, status))
            .into()
    }

    fn toggle<'a>(
        &self,
        label: impl Into<String>,
        on: bool,
        msg: Option<Message>,
    ) -> Element<'a, Message> {
        self.btn(
            label,
            if on {
                ButtonKind::Checked
            } else {
                ButtonKind::Normal
            },
            msg,
        )
    }

    fn tip<'a>(
        &self,
        content: impl Into<Element<'a, Message>>,
        tip: impl Into<String>,
    ) -> Element<'a, Message> {
        let t = self.theme;
        tooltip(
            content,
            container(text(tip.into()).size(12))
                .padding(6)
                .max_width(420)
                .style(move |_| t.container_style(ContainerKind::Menu)),
            tooltip::Position::Bottom,
        )
        .delay(Duration::from_millis(500))
        .into()
    }

    fn muted<'a>(&self, s: impl Into<String>) -> iced::widget::Text<'a> {
        text(s.into()).color(self.theme.muted)
    }

    fn group<'a>(
        &self,
        title: &'a str,
        content: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let t = self.theme;
        container(column![text(title).size(12).color(t.muted), content.into()].spacing(4))
            .padding([4, 8])
            .width(Length::Fill)
            .style(move |_| t.container_style(ContainerKind::Group))
            .into()
    }

    fn checkbox<'a>(
        &self,
        label: impl Into<String>,
        on: bool,
        msg: Option<fn(bool) -> Message>,
    ) -> Element<'a, Message> {
        let cb = checkbox(on).label(label.into()).size(16).spacing(6);
        match msg {
            Some(f) => cb.on_toggle(f).into(),
            None => cb.into(),
        }
    }

    fn menu_bar(&self) -> Element<'_, Message> {
        let t = self.theme;
        let item = |label: &str, kind: MenuKind| -> Element<'_, Message> {
            let open = self.menu == Some(kind);
            button(text(label.to_owned()).size(13))
                .padding([4, 10])
                .on_press(Message::OpenMenu(if open { None } else { Some(kind) }))
                .style(move |_, status| {
                    t.button_style(
                        ButtonKind::Menu,
                        if open {
                            button::Status::Hovered
                        } else {
                            status
                        },
                    )
                })
                .into()
        };
        container(
            row![
                item("View", MenuKind::View),
                item("Settings", MenuKind::Settings),
                item("Help", MenuKind::Help)
            ]
            .spacing(2),
        )
        .width(Length::Fill)
        .padding([2, 4])
        .style(move |_| t.container_style(ContainerKind::Bar))
        .into()
    }

    fn menu_dropdown(&self, menu: MenuKind) -> Element<'_, Message> {
        let t = self.theme;
        let entry = |label: String, checked: Option<bool>, msg: Message| -> Element<'_, Message> {
            let mark = match checked {
                Some(true) => "\u{2713}  ",
                Some(false) => "     ",
                None => "",
            };
            button(text(format!("{mark}{label}")).size(13))
                .width(Length::Fill)
                .padding([4, 10])
                .on_press(Message::MenuPick(Box::new(msg)))
                .style(move |_, status| t.button_style(ButtonKind::Menu, status))
                .into()
        };
        let sep = || -> Element<'_, Message> {
            container(space().height(1))
                .width(Length::Fill)
                .style(move |_| container::Style {
                    background: Some(t.edge.into()),
                    ..Default::default()
                })
                .into()
        };
        let (items, left): (Vec<Element<'_, Message>>, f32) = match menu {
            MenuKind::View => {
                let mut v = vec![
                    entry(
                        "Spectrum & waterfall".into(),
                        Some(self.settings.show_spectrum),
                        Message::ToggleSpectrum(!self.settings.show_spectrum),
                    ),
                    entry(
                        "Protocol log".into(),
                        Some(self.show_log),
                        Message::ToggleLog(!self.show_log),
                    ),
                    sep(),
                ];
                for (key, label) in GROUPS {
                    let on = self.group_visible(key);
                    v.push(entry(
                        label.into(),
                        Some(on),
                        Message::ShowGroup {
                            key: key.to_owned(),
                            on: !on,
                        },
                    ));
                }
                v.push(sep());
                v.push(entry(
                    "Full screen    F11".into(),
                    Some(self.fullscreen),
                    Message::ToggleFullscreen,
                ));
                let cw = self.settings.flag("cw_tuner", true);
                v.push(entry(
                    "CW tuner indicator".into(),
                    Some(cw),
                    Message::CwTuner(!cw),
                ));
                v.push(entry(
                    "DX spots on spectrum".into(),
                    Some(self.show_spots),
                    Message::ShowSpots(!self.show_spots),
                ));
                (v, 4.0)
            }
            MenuKind::Settings => {
                let mut v = vec![
                    entry(
                        "Settings...".into(),
                        None,
                        Message::OpenOverlay(Overlay::Settings),
                    ),
                    sep(),
                ];
                v.push(
                    container(text("Theme").size(12).color(t.muted))
                        .padding([2, 10])
                        .into(),
                );
                for th in themes::THEMES {
                    v.push(entry(
                        th.name.into(),
                        Some(th.name == self.theme.name),
                        Message::SetTheme(th.name.into()),
                    ));
                }
                (v, 60.0)
            }
            MenuKind::Help => (
                vec![entry(
                    "About".into(),
                    None,
                    Message::OpenOverlay(Overlay::About),
                )],
                136.0,
            ),
        };
        let panel = container(
            Column::with_children(items)
                .spacing(1)
                .width(Length::Fixed(240.0)),
        )
        .padding(4)
        .style(move |_| t.container_style(ContainerKind::Menu));
        stack![
            mouse_area(container(space()).width(Length::Fill).height(Length::Fill))
                .on_press(Message::OpenMenu(None)),
            container(opaque(panel)).padding(Padding {
                top: 30.0,
                left,
                right: 0.0,
                bottom: 0.0
            }),
        ]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn vfo_row(&self) -> Element<'_, Message> {
        let t = self.theme;
        let clock = container(
            column![
                text(self.clock.clone())
                    .size(32)
                    .font(MONO_SEMIBOLD)
                    .shaping(iced::widget::text::Shaping::Advanced) // see widgets::label
                    .color(t.accent),
                text("UTC").size(13).font(BOLD).color(t.muted),
            ]
            .align_x(Alignment::Center),
        )
        .padding([4, 14])
        .height(Length::Fixed(FrequencyDisplay::MIN_HEIGHT))
        .align_y(Vertical::Center)
        .style(move |_| t.container_style(ContainerKind::Clock));
        row![
            self.freq.view().map(Message::Freq),
            self.tip(clock, "Coordinated Universal Time (UTC)")
        ]
        .spacing(10)
        .align_y(Alignment::Center)
        .into()
    }

    fn info_row(&self) -> Element<'_, Message> {
        let st = &self.state;
        let device = self.muted(st.device.clone());
        let device: Element<'_, Message> = if st.protocol.is_empty() {
            device.into()
        } else {
            self.tip(device, format!("TCI protocol: {}", st.protocol))
        };
        let steps: Vec<StepChoice> = STEPS.iter().map(|&(l, hz)| StepChoice(l, hz)).collect();
        let current = steps.iter().find(|s| s.1 == self.step).cloned();
        let zooms: Vec<ZoomChoice> = ZOOM_LEVELS.iter().map(|&z| ZoomChoice(z)).collect();
        let zoom = self.tip(
            pick_list(zooms, Some(ZoomChoice(self.zoom)), |z: ZoomChoice| {
                Message::ZoomSelected(z.0)
            })
            .text_size(13),
            "Spectrum and waterfall zoom (display only; the radio's own span is not changed)",
        );
        let fs = self.tip(
            self.btn(
                if self.fullscreen {
                    "\u{26f6} Exit full screen"
                } else {
                    "\u{26f6} Full screen"
                },
                ButtonKind::Normal,
                Some(Message::ToggleFullscreen),
            ),
            "Full screen without window borders (F11; Esc to leave)",
        );
        row![
            device,
            space::horizontal(),
            text("Step"),
            pick_list(steps, current, |s: StepChoice| Message::StepSelected(s.1)).text_size(13),
            self.btn(
                "\u{25c0} \u{2212}",
                ButtonKind::Normal,
                Some(Message::TuneBy(-self.step))
            ),
            self.btn(
                "+ \u{25b6}",
                ButtonKind::Normal,
                Some(Message::TuneBy(self.step))
            ),
            space().width(12),
            text("Zoom"),
            zoom,
            space().width(12),
            fs,
        ]
        .spacing(6)
        .align_y(Alignment::Center)
        .into()
    }

    /// Radio status as reported by the panel server (read-only); None when there is nothing to show.
    fn status_strip(&self) -> Option<Element<'_, Message>> {
        let mut parts: Vec<Element<'_, Message>> = Vec::new();
        let sep = || -> Element<'_, Message> { text("  \u{b7}  ").color(hex(0x55637d)).into() };
        for item in self.info.status_items() {
            if !parts.is_empty() {
                parts.push(sep());
            }
            parts.push(text(item.label).color(hex(0x8ea0bd)).into());
            parts.push(text(" ").into());
            parts.push(
                text(item.value)
                    .color(if item.highlighted {
                        hex(0xf0a830)
                    } else {
                        hex(0x55637d)
                    })
                    .into(),
            );
        }
        if json_truthy(self.info.ft8.get("open")) {
            if !parts.is_empty() {
                parts.push(sep());
            }
            let tag = if json_truthy(self.info.ft8.get("tx")) {
                "TX"
            } else {
                "RX"
            };
            parts.push(
                text(format!("FT8 app open ({tag})"))
                    .color(hex(0x3ddc97))
                    .into(),
            );
        }
        if parts.is_empty() {
            return None;
        }
        Some(self.tip(
            Row::with_children(parts),
            "Radio status as reported by the radio's panel server (read-only)",
        ))
    }

    fn cw_box(&self) -> Element<'_, Message> {
        let t = self.theme;
        let view = container(
            scrollable(
                text(self.cw_text.clone())
                    .font(Font::MONOSPACE)
                    .size(14)
                    .color(t.accent)
                    .width(Length::Fill),
            )
            .anchor_bottom()
            .height(Length::Fixed(66.0))
            .width(Length::Fill),
        )
        .padding([4, 6])
        .style(move |_| container::Style {
            background: Some(t.panel.into()),
            border: iced::Border {
                color: t.edge2,
                width: 1.0,
                radius: 6.0.into(),
            },
            ..Default::default()
        });
        self.group(
            "CW decoder (decoded by the radio)",
            row![
                view,
                self.btn("Clear", ButtonKind::Normal, Some(Message::ClearCw))
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
    }

    fn band_group(&self) -> Element<'_, Message> {
        let current = Self::band_of(self.state.freq()).map(|b| b.0);
        let buttons: Vec<Element<'_, Message>> = BANDS
            .iter()
            .map(|b| {
                self.toggle(
                    format!("{}m", b.0),
                    current == Some(b.0),
                    Some(Message::PickBand(b.0.to_owned())),
                )
            })
            .collect();
        self.group("Band", Row::with_children(buttons).spacing(3).wrap())
    }

    fn mode_group(&self) -> Element<'_, Message> {
        let st = &self.state;
        let names: Vec<String> = if st.modulations.is_empty() {
            DEFAULT_MODES.iter().map(|s| (*s).to_owned()).collect()
        } else {
            st.modulations.clone()
        };
        let buttons: Vec<Element<'_, Message>> = names
            .into_iter()
            .map(|m| self.toggle(mode_label(&m), m == st.mode, Some(Message::PickMode(m))))
            .collect();
        self.group("Mode", Row::with_children(buttons).spacing(3).wrap())
    }

    fn receiver_group(&self) -> Element<'_, Message> {
        let st = &self.state;
        let mut filters: Vec<Element<'_, Message>> =
            vec![text("Filter").width(Length::Fixed(44.0)).into()];
        for (label, lo, hi) in Self::filter_presets(&st.mode) {
            let on = (lo, hi) == (st.filter_lo, st.filter_hi);
            filters.push(self.toggle(label, on, Some(Message::PickFilter { lo, hi })));
        }
        filters.push(space::horizontal().into());
        let bw = (st.filter_hi - st.filter_lo).abs();
        filters.push(
            text(format!(
                "{}\u{2026}{} Hz  ({:.1} kHz)",
                st.filter_lo,
                st.filter_hi,
                bw as f64 / 1000.0
            ))
            .into(),
        );
        let agc_options: Vec<String> = AGC_MODES.iter().map(|s| (*s).to_owned()).collect();
        let agc = if st.agc.is_empty() {
            None
        } else {
            Some(st.agc.clone())
        };
        let line2 = row![
            text("AGC").width(Length::Fixed(44.0)),
            pick_list(agc_options, agc, Message::PickAgc).text_size(13),
            space().width(12),
            self.checkbox("RIT", st.rit_enable, Some(Message::RitEnable)),
            self.btn(
                "\u{2212}",
                ButtonKind::Normal,
                Some(Message::RitOffset(st.rit_offset - 10))
            ),
            text_input("0", &self.rit_edit)
                .on_input(Message::RitOffsetEdit)
                .on_submit(Message::RitOffsetSubmit)
                .width(Length::Fixed(64.0))
                .size(13),
            text("Hz"),
            self.btn(
                "+",
                ButtonKind::Normal,
                Some(Message::RitOffset(st.rit_offset + 10))
            ),
            space().width(12),
            self.checkbox("Split", st.split, Some(Message::Split)),
            self.checkbox("Lock", st.lock, Some(Message::Lock)),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        // radio keys (pressed over the panel socket; PRE and ATU state comes back from the radio)
        let ps = &self.info.state;
        let key_btn = |key: RadioKey, label: &str, tip: &str, lit: bool| -> Element<'_, Message> {
            let kind = if lit {
                ButtonKind::On
            } else {
                ButtonKind::Normal
            };
            self.tip(
                self.btn(label, kind, self.panel_up.then_some(Message::PressKey(key))),
                tip,
            )
        };
        let paired = self.paired();
        let mut keys: Vec<Element<'_, Message>> = vec![
            text("Keys").width(Length::Fixed(44.0)).into(),
            key_btn(RadioKey::Pre, "PRE", "Preamp key (cycles the radio's preamp setting)", json_truthy(ps.get("pre"))),
            key_btn(RadioKey::Ab, "A/B", "Swap VFO A and B", json_truthy(ps.get("vfo"))),
            key_btn(RadioKey::Vm, "V/M", "VFO / memory", false),
            key_btn(RadioKey::Fst, "FST", "Fast tuning", false),
            key_btn(RadioKey::Atu, "ATU", "Antenna tuner on/off", json_truthy(ps.get("atu"))),
            self.tip(
                self.btn(
                    "Tune ATU",
                    ButtonKind::Normal,
                    self.atu_tune_enabled().then_some(Message::TuneAtu),
                ),
                "Starts an antenna-tuner cycle: the radio TRANSMITS a carrier while it tunes. Needs 'Enable transmit \
                 controls'.",
            ),
        ];
        if self.panel_up && !paired {
            keys.push(self.tip(
                self.btn("Pair...", ButtonKind::Normal, Some(Message::OpenPair)),
                "These keys need this app to be paired with the radio (6-digit code)",
            ));
        }
        self.group(
            "Receiver",
            column![
                Row::with_children(filters)
                    .spacing(3)
                    .align_y(Alignment::Center),
                line2,
                Row::with_children(keys)
                    .spacing(3)
                    .align_y(Alignment::Center)
                    .wrap(),
            ]
            .spacing(4),
        )
    }

    fn audio_group(&self) -> Element<'_, Message> {
        let sound = self.toggle(
            "Sound",
            self.sound_on,
            self.audio_out_ok.then_some(Message::Sound(!self.sound_on)),
        );
        let sound = if self.audio_out_ok {
            sound
        } else {
            self.tip(sound, "No audio output device was found")
        };
        let vol = (self.rx.volume() * 100.0).round() as u8;
        self.group(
            "Audio",
            row![
                sound,
                text("Volume"),
                slider(0..=100u8, vol, |v| Message::Volume(f32::from(v) / 100.0))
                    .width(Length::Fill),
                self.toggle(
                    "Mute",
                    self.rx.muted(),
                    Some(Message::Mute(!self.rx.muted()))
                ),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
    }

    fn recorder_group(&self) -> Element<'_, Message> {
        let busy = self.player.is_some();
        let rec = self.tip(
            self.btn(
                "\u{25cf} Rec",
                if self.recording { ButtonKind::Rec } else { ButtonKind::Normal },
                Some(Message::Record(!self.recording)),
            ),
            "Record the radio's receive audio to a WAV file (48 kHz, 16 bit, stereo). The file name has the UTC time, \
             frequency and mode.",
        );
        let r1 = row![
            rec,
            text(self.rec_time.clone()).width(Length::Fixed(48.0)),
            text(self.rec_info.clone()).width(Length::Fill),
            self.btn("Folder", ButtonKind::Normal, Some(Message::OpenRecFolder)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        let level = (self.play_level * 100.0).round() as u8;
        let play_name: Element<'_, Message> = match &self.play_path {
            Some(p) => self.tip(
                text(self.play_name()).width(Length::Fill),
                p.display().to_string(),
            ),
            None => text(self.play_name()).width(Length::Fill).into(),
        };
        let r2 = row![
            self.btn("File...", ButtonKind::Normal, (!busy).then_some(Message::ChoosePlayFile)),
            container(play_name).width(Length::Fill),
            text("Level"),
            self.tip(
                slider(5..=100u8, level.max(5), |v| Message::PlayLevel(f32::from(v) / 100.0)).width(Length::Fixed(120.0)),
                "Audio level sent to the radio (watch ALC in the TX meter; it can be changed while the file plays)",
            ),
            text(format!("{level}%")).width(Length::Fixed(40.0)),
            self.tip(
                self.btn("\u{25b6} Transmit file", ButtonKind::Normal, self.play_ready().then_some(Message::Play)),
                "Transmit the chosen WAV file. Needs 'Enable transmit controls'. Uses the radio's current frequency, \
                 mode and power.",
            ),
            self.btn("\u{25a0} Stop", ButtonKind::Normal, busy.then_some(Message::StopPlayback)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        self.group("Recorder / playback", column![r1, r2].spacing(4))
    }

    fn ptt_button(&self) -> Element<'_, Message> {
        let t = self.theme;
        let enabled = self.tx_enable;
        let status = if !enabled {
            button::Status::Disabled
        } else if self.ptt_on {
            button::Status::Pressed
        } else {
            button::Status::Active
        };
        let kind = if self.ptt_on {
            ButtonKind::PttActive
        } else {
            ButtonKind::Ptt
        };
        let style = t.button_style(kind, status);
        let face = container(text("PTT  (hold)").font(BOLD).size(14))
            .padding(12)
            .width(Length::Fill)
            .align_x(Horizontal::Center)
            .style(move |_| container::Style {
                background: style.background,
                text_color: Some(style.text_color),
                border: style.border,
                ..Default::default()
            });
        if !enabled {
            return face.into();
        }
        // a container, not a button: a button would capture the press before the mouse area sees it
        mouse_area(face)
            .on_press(Message::PttPressed)
            .on_release(Message::PttReleased)
            .on_exit(Message::PttReleased)
            .interaction(mouse::Interaction::Pointer)
            .into()
    }

    fn transmit_group(&self) -> Element<'_, Message> {
        let t = self.theme;
        let en = self.tx_enable;
        let pc_mic = checkbox(self.pc_mic)
            .label("Use this computer's microphone (experimental)")
            .size(16)
            .spacing(6);
        let pc_mic: Element<'_, Message> = if en && self.audio_in_ok {
            pc_mic.on_toggle(Message::PcMic).into()
        } else {
            pc_mic.into()
        };
        let drive = self.tip(
            slider(0..=100u8, self.drive.clamp(0, 100) as u8, |v| {
                Message::DriveChanged(i64::from(v))
            })
            .on_release(Message::DriveRelease)
            .width(Length::Fill),
            "Transmit power, 0.1 - 10 W in steps of about 0.1 W (TCI drive 0-100)",
        );
        let drive_lbl = if self.drive_sent.is_none() && self.drive_local_at.is_none() {
            "-".to_owned()
        } else {
            power_text(self.drive)
        };
        let limit_input = text_input("120", &self.tx_limit_edit)
            .width(Length::Fixed(56.0))
            .size(13);
        let limit_input = if en {
            limit_input
                .on_input(Message::TxLimitEdit)
                .on_submit(Message::TxLimitSubmit)
        } else {
            limit_input
        };
        let mut limit_row = row![
            text("Auto-unkey after").width(Length::Fixed(120.0)),
            self.btn(
                "\u{2212}",
                ButtonKind::Normal,
                en.then_some(Message::TxLimitChanged(self.tx_limit_s.saturating_sub(5))),
            ),
            limit_input,
            text("s"),
            self.btn(
                "+",
                ButtonKind::Normal,
                en.then_some(Message::TxLimitChanged(self.tx_limit_s + 5))
            ),
            space::horizontal(),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        if self.state.trx {
            limit_row = limit_row.push(
                container(text("\u{25cf} TRANSMITTING").font(BOLD))
                    .padding(4)
                    .width(Length::FillPortion(1))
                    .align_x(Horizontal::Center)
                    .style(move |_| t.container_style(ContainerKind::TxBanner)),
            );
        }
        let body = column![
            self.checkbox(
                "Enable transmit controls (you are responsible for what goes on air)",
                en,
                Some(Message::TxEnable)
            ),
            row![
                container(self.ptt_button()).width(Length::FillPortion(1)),
                container(pc_mic).width(Length::FillPortion(1))
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            row![
                text("Power").width(Length::Fixed(120.0)),
                drive,
                text(drive_lbl).width(Length::Fixed(56.0)),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            limit_row,
        ]
        .spacing(4);
        container(body)
            .padding([6, 8])
            .width(Length::Fill)
            .style(move |_| t.container_style(ContainerKind::TxGroup))
            .into()
    }

    fn log_view(&self) -> Element<'_, Message> {
        let lines: Vec<Element<'_, Message>> = self
            .log
            .iter()
            .map(|l| text(l.clone()).font(Font::MONOSPACE).size(12).into())
            .collect();
        self.group(
            "Protocol log",
            container(scrollable(Column::with_children(lines).width(Length::Fill)).anchor_bottom())
                .height(Length::Fixed(160.0))
                .width(Length::Fill),
        )
    }

    fn status_bar(&self) -> Element<'_, Message> {
        let t = self.theme;
        let (dot, label) = match &self.tci_status {
            LinkStatus::Connected => (hex(0x3ddc97), "Connected".to_owned()),
            LinkStatus::Connecting(url) => (hex(0xf0a830), format!("Connecting to {url}")),
            LinkStatus::Disconnected(d)
                if d.is_empty() && !self.connected_wanted && self.state.device.is_empty() =>
            {
                (hex(0xff8a8a), "Not connected".to_owned())
            }
            LinkStatus::Disconnected(d) => {
                (hex(0xff8a8a), format!("Disconnected {d}").trim().to_owned())
            }
        };
        let message = self
            .status_message
            .as_ref()
            .map(|(m, _)| m.clone())
            .unwrap_or_default();
        container(
            row![
                text(message).size(12).width(Length::Fill),
                text("\u{25cf}").color(dot).size(12),
                text(label).size(12),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .padding([3, 8])
        .width(Length::Fill)
        .style(move |_| t.container_style(ContainerKind::Bar))
        .into()
    }

    // dialogs

    fn dialog(&self) -> Element<'_, Message> {
        let t = self.theme;
        let (title, body, width): (String, Element<'_, Message>, f32) = match &self.overlay {
            Overlay::None => return space().into(),
            Overlay::FrequencyEntry(value) => (
                "Set frequency".into(),
                column![
                    text("Frequency (MHz, e.g. 14.074):"),
                    text_input("14.074", value)
                        .id(iced::widget::Id::new(FREQ_ENTRY_ID))
                        .on_input(Message::FrequencyEntryChanged)
                        .on_submit(Message::FrequencyEntrySubmit),
                    self.ok_cancel("OK", Message::FrequencyEntrySubmit),
                ]
                .spacing(10)
                .into(),
                360.0,
            ),
            Overlay::Pair { code, name } => (
                "Pair with the radio".into(),
                column![
                    text(
                        "A 6-digit code is now on the radio's screen (for two minutes).\nIf it is gone: Settings > \
                         General > BROWSER REMOTE > Pair code."
                    ),
                    row![
                        text("Code").width(Length::Fixed(60.0)),
                        text_input("123456", code)
                            .id(iced::widget::Id::new(PAIR_CODE_ID))
                            .on_input(Message::PairCodeChanged)
                            .on_submit(Message::PairSubmit),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                    row![
                        text("Name").width(Length::Fixed(60.0)),
                        text_input("", name).on_input(Message::PairNameChanged).on_submit(Message::PairSubmit),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                    row![
                        self.btn("Show a new code", ButtonKind::Normal, Some(Message::RequestPairCode)),
                        space::horizontal(),
                        self.btn("Cancel", ButtonKind::Normal, Some(Message::CloseOverlay)),
                        self.btn("OK", ButtonKind::Checked, Some(Message::PairSubmit)),
                    ]
                    .spacing(8),
                ]
                .spacing(10)
                .into(),
                460.0,
            ),
            Overlay::Settings => ("Settings".into(), self.settings_dialog(), 600.0),
            Overlay::About => ("About X6100 TCI Remote".into(), self.about(), 520.0),
            Overlay::ConfirmPlay => {
                let st = &self.state;
                let name = self
                    .play_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "the file".to_owned());
                let secs = self.pending_player.as_ref().map(|p| p.seconds()).unwrap_or(0.0);
                (
                    "Transmit file".into(),
                    column![
                        text(format!(
                            "Transmit {name} ({secs:.0} s)\non {:.3} kHz {} at {}?\n\nYou are responsible for what goes \
                             on air.",
                            st.freq() as f64 / 1000.0,
                            mode_label(&st.mode),
                            power_text(self.drive)
                        )),
                        row![
                            space::horizontal(),
                            self.btn("Yes", ButtonKind::Normal, Some(Message::PlayConfirmed)),
                            self.btn("No", ButtonKind::Checked, Some(Message::CloseOverlay)),
                        ]
                        .spacing(8),
                    ]
                    .spacing(12)
                    .into(),
                    440.0,
                )
            }
            Overlay::Warning { title, text: body } => (
                title.clone(),
                column![
                    text(body.clone()),
                    row![space::horizontal(), self.btn("OK", ButtonKind::Checked, Some(Message::CloseOverlay))],
                ]
                .spacing(12)
                .into(),
                460.0,
            ),
        };
        let panel = container(column![text(title).size(16).font(BOLD), body].spacing(12))
            .padding(16)
            .width(Length::Fixed(width))
            .style(move |_| t.container_style(ContainerKind::Dialog));
        stack![
            opaque(
                container(space())
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .style(move |_| t.container_style(ContainerKind::Backdrop))
            ),
            center(opaque(panel)),
        ]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn ok_cancel(&self, ok: &str, msg: Message) -> Element<'_, Message> {
        row![
            space::horizontal(),
            self.btn("Cancel", ButtonKind::Normal, Some(Message::CloseOverlay)),
            self.btn(ok.to_owned(), ButtonKind::Checked, Some(msg)),
        ]
        .spacing(8)
        .into()
    }

    fn about(&self) -> Element<'_, Message> {
        let link = |url: &'static str| -> Element<'_, Message> {
            let t = self.theme;
            button(text(url).size(13).color(t.accent))
                .padding(0)
                .on_press(Message::OpenUrl(url.to_owned()))
                .style(move |_, _| button::Style {
                    text_color: t.accent,
                    ..Default::default()
                })
                .into()
        };
        column![
            text(format!("X6100 TCI Remote {}", env!("CARGO_PKG_VERSION"))).size(18).font(BOLD),
            text("An independent desktop remote controller for the Xiegu X6100 and X6200."),
            text(
                "This app is not affiliated with OpenX6X00. It works alongside the OpenX6X00 firmware, which provides \
                 the TCI and panel servers it talks to, and works only with that firmware, not with the stock Xiegu \
                 firmware."
            ),
            link("https://openx6x00.org/"),
            text(
                "Credits: thanks to all the authors and contributors of OpenX6X00, including RF.Guru (Joeri Van Dooren \
                 ON6URE), for their open-source firmware."
            ),
            text("Free and open for anyone to use and develop (LGPL-2.1-or-later). You are responsible for what goes on air."),
            text("Bugs and reports:"),
            link("https://github.com/amystikis/x6100-tci-remote"),
            row![space::horizontal(), self.btn("Close", ButtonKind::Checked, Some(Message::CloseOverlay))],
        ]
        .spacing(8)
        .into()
    }

    fn settings_dialog(&self) -> Element<'_, Message> {
        let tab = |label: &str, which: SettingsTab| -> Element<'_, Message> {
            self.toggle(
                label.to_owned(),
                self.settings_tab == which,
                Some(Message::SettingsTab(which)),
            )
        };
        let tabs = row![
            tab("Connection", SettingsTab::Connection),
            tab("Display", SettingsTab::Display),
            tab("Operating", SettingsTab::Operating),
            tab("Keyboard", SettingsTab::Keyboard),
        ]
        .spacing(4);
        let page = match self.settings_tab {
            SettingsTab::Connection => self.connection_tab(),
            SettingsTab::Display => self.display_tab(),
            SettingsTab::Operating => self.operating_tab(),
            SettingsTab::Keyboard => self.keyboard_tab(),
        };
        column![
            tabs,
            container(page).padding([8, 0]).height(Length::Shrink),
            row![
                space::horizontal(),
                self.btn("Close", ButtonKind::Normal, Some(Message::CloseOverlay))
            ],
        ]
        .spacing(8)
        .into()
    }

    fn connection_tab(&self) -> Element<'_, Message> {
        let paired = self.paired();
        let pair_state = if !self.panel_up {
            "Not available (the panel server is not connected)".to_owned()
        } else if paired {
            format!("Paired ({})", self.info.role)
        } else {
            "Not paired: the radio keys (PRE, A/B, V/M, FST, ATU) are off".to_owned()
        };
        let radios: Vec<String> = self.settings.radios.clone();
        column![
            row![
                text("Radio").width(Length::Fixed(80.0)),
                text_input("radio address, e.g. 192.168.0.150", &self.address)
                    .on_input(Message::AddressChanged)
                    .on_submit(Message::ToggleConnection)
                    .width(Length::Fill),
                pick_list(radios, None::<String>, Message::PickRadio)
                    .placeholder("Saved")
                    .text_size(13)
                    .width(Length::Fixed(110.0)),
                self.btn(
                    if self.connected_wanted {
                        "Disconnect"
                    } else {
                        "Connect"
                    },
                    ButtonKind::Normal,
                    Some(Message::ToggleConnection)
                ),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            row![
                text("Radio keys").width(Length::Fixed(80.0)),
                text(pair_state).width(Length::Fill),
                self.tip(
                    self.btn(
                        if paired { "Re-pair..." } else { "Pair..." },
                        ButtonKind::Normal,
                        self.panel_up.then_some(Message::OpenPair)
                    ),
                    "Pair this app with the radio (6-digit code shown on the radio's screen)",
                ),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        ]
        .spacing(10)
        .into()
    }

    fn display_tab(&self) -> Element<'_, Message> {
        let s = &self.settings;
        let wf = valid_choice(
            s,
            "waterfall_scheme",
            DEFAULT_WATERFALL,
            &spectrum_view::waterfall_scheme_names(),
        );
        let sp = valid_choice(
            s,
            "spectrum_scheme",
            DEFAULT_SPECTRUM,
            &spectrum_view::spectrum_scheme_names(),
        );
        let spots = valid_choice(
            s,
            "spot_scheme",
            DEFAULT_SPOTS,
            &spectrum_view::spot_scheme_names(),
        );
        let (nf_auto, nf_off, nf_con) = self.nf;
        let (tr_auto, tr_off) = self.tr;
        let pct = |v: f32| (v * 100.0).round() as i32;
        let form_row = |label: &str, w: Element<'static, Message>| -> Element<'static, Message> {
            row![text(label.to_owned()).width(Length::Fixed(150.0)), w]
                .spacing(8)
                .align_y(Alignment::Center)
                .into()
        };
        let (nfo, nfc, tro) = (pct(nf_off), pct(nf_con), pct(tr_off));
        column![
            form_row(
                "Waterfall colours",
                pick_list(
                    spectrum_view::waterfall_scheme_names(),
                    Some(wf),
                    Message::WaterfallScheme
                )
                .text_size(13)
                .into()
            ),
            form_row(
                "Spectrum colour",
                pick_list(
                    spectrum_view::spectrum_scheme_names(),
                    Some(sp),
                    Message::SpectrumScheme
                )
                .text_size(13)
                .into()
            ),
            form_row(
                "DX call-sign colour",
                pick_list(
                    spectrum_view::spot_scheme_names(),
                    Some(spots),
                    Message::SpotScheme
                )
                .text_size(13)
                .into()
            ),
            checkbox(tr_auto)
                .label("Auto noise floor on the spectrum trace")
                .on_toggle(move |a| Message::TraceFloor {
                    auto: a,
                    offset: tr_off
                }),
            form_row(
                "Spectrum floor",
                row![
                    slider(-10..=30, tro, move |v: i32| Message::TraceFloor {
                        auto: tr_auto,
                        offset: v as f32 / 100.0
                    }),
                    text(format!("{tro:+} %")).width(Length::Fixed(48.0)),
                ]
                .spacing(8)
                .into()
            ),
            checkbox(nf_auto)
                .label("Auto noise floor (follows the noise by itself)")
                .on_toggle(move |a| Message::NoiseFloor {
                    auto: a,
                    offset: nf_off,
                    contrast: nf_con
                }),
            form_row(
                "Noise floor",
                row![
                    slider(-10..=30, nfo, move |v: i32| Message::NoiseFloor {
                        auto: nf_auto,
                        offset: v as f32 / 100.0,
                        contrast: nf_con
                    }),
                    text(format!("{nfo:+} %")).width(Length::Fixed(48.0)),
                ]
                .spacing(8)
                .into()
            ),
            form_row(
                "Contrast",
                row![
                    slider(50..=200, nfc, move |v: i32| Message::NoiseFloor {
                        auto: nf_auto,
                        offset: nf_off,
                        contrast: v as f32 / 100.0
                    }),
                    text(format!("{nfc} %")).width(Length::Fixed(48.0)),
                ]
                .spacing(8)
                .into()
            ),
            row![self.btn("Reset", ButtonKind::Normal, Some(Message::ResetDisplay))],
        ]
        .spacing(8)
        .into()
    }

    fn operating_tab(&self) -> Element<'_, Message> {
        column![
            self.checkbox("Automatic mode by band and segment", self.auto_mode_on, Some(Message::AutoMode)),
            self.muted(
                "When the frequency moves into another band or segment the mode follows:\n  - 160, 80, 60 and 40 m: \
                 LSB; 30 m and up: USB\n  - digital segments of the radio's band plan: DIGU\n  - CW segments: CW\nNot \
                 while transmitting or with the dial locked. AM/FM are never changed, and a mode you\npick by hand \
                 stays while you tune inside the same segment."
            ),
            row![
                text("Recordings folder").width(Length::Fixed(130.0)),
                text(self.rec_dir().display().to_string()).width(Length::Fill),
                self.btn("Choose...", ButtonKind::Normal, Some(Message::ChooseRecDir)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        ]
        .spacing(10)
        .into()
    }

    fn keyboard_tab(&self) -> Element<'_, Message> {
        let t = self.theme;
        let key_box = container(text(self.ptt_key.clone()).font(BOLD))
            .padding([4, 10])
            .style(move |_| t.container_style(ContainerKind::Panel));
        column![
            self.checkbox(
                "Hold a key to transmit (push-to-talk) while this window is active",
                self.ptt_key_on,
                Some(Message::PttKeyEnabled)
            ),
            row![
                text("PTT key").width(Length::Fixed(80.0)),
                key_box,
                self.tip(
                    self.btn(
                        if self.capturing_ptt_key { "Press a key..." } else { "Change..." },
                        if self.capturing_ptt_key { ButtonKind::Checked } else { ButtonKind::Normal },
                        self.ptt_key_on.then_some(Message::CapturePttKey),
                    ),
                    "Click, then press the key to use. Keys with Ctrl/Alt/Meta and keys that already do something else \
                     (arrows, Esc, F11, Tab) are not accepted.",
                ),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            row![self.btn("Reset to Space", ButtonKind::Normal, Some(Message::PttKeyChosen("Space".to_owned())))],
            text(self.ptt_key_note.clone()),
            self.muted(
                "Still needs 'Enable transmit' ticked. Ignored while typing in a text or number field,\nand the radio \
                 is unkeyed when the window loses focus."
            ),
        ]
        .spacing(10)
        .into()
    }
}

const FREQ_ENTRY_ID: &str = "freq_entry";
const PAIR_CODE_ID: &str = "pair_code";

/// A tuning step in the Step drop-down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StepChoice(&'static str, i64);

impl std::fmt::Display for StepChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// A display zoom in the Zoom drop-down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ZoomChoice(u32);

impl std::fmt::Display for ZoomChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x", self.0)
    }
}

fn utc_clock() -> String {
    chrono::Utc::now().format("%H:%M:%S").to_string()
}

fn sleep_then(d: Duration, msg: Message) -> Task<Message> {
    // the timer is created when first polled, i.e. on the executor's runtime
    Task::perform(async move { tokio::time::sleep(d).await }, move |()| {
        msg.clone()
    })
}

/// A saved choice if it is one of `options`, else the default.
fn valid_choice(s: &Settings, name: &str, default: &str, options: &[String]) -> String {
    let v = s.choice(name, default);
    if options.contains(&v) {
        v
    } else {
        default.to_owned()
    }
}

/// (auto, offset, contrast) of the waterfall noise floor; defaults on a bad value.
fn noise_floor_settings(s: &Settings) -> (bool, f32, f32) {
    let auto = s.choice("nf_auto", "1") != "0";
    match (
        s.choice("nf_offset", "0").parse::<f32>(),
        s.choice("nf_contrast", "1").parse::<f32>(),
    ) {
        (Ok(o), Ok(c)) => (auto, o, c),
        _ => (true, 0.0, 1.0),
    }
}

/// (auto, offset) of the spectrum trace floor; defaults on a bad value.
fn trace_floor_settings(s: &Settings) -> (bool, f32) {
    match s.choice("tr_offset", "0").parse::<f32>() {
        Ok(o) => (s.choice("tr_auto", "1") != "0", o),
        Err(_) => (true, 0.0),
    }
}

/// Runtime events the app listens to (a plain fn: `listen_with` takes no closures).
fn runtime_event(event: iced::Event, status: event::Status, id: window::Id) -> Option<Message> {
    match event {
        // presses captured by a widget (typing in a text field, the focused frequency display) are not ours
        iced::Event::Keyboard(k @ keyboard::Event::KeyPressed { .. }) => {
            (status == event::Status::Ignored).then_some(Message::Keyboard(k))
        }
        // a release is always seen, so a held PTT key can never stick
        iced::Event::Keyboard(k @ keyboard::Event::KeyReleased { .. }) => {
            Some(Message::Keyboard(k))
        }
        iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
            Some(Message::MouseReleased)
        }
        iced::Event::Window(window::Event::Opened { .. }) => Some(Message::WindowOpened(id)),
        iced::Event::Window(window::Event::Focused) => Some(Message::WindowFocus(true)),
        iced::Event::Window(window::Event::Unfocused) => Some(Message::WindowFocus(false)),
        iced::Event::Window(window::Event::CloseRequested) => {
            Some(Message::WindowCloseRequested(id))
        }
        iced::Event::Window(window::Event::Resized(size)) => Some(Message::WindowResized(size)),
        iced::Event::Window(window::Event::Moved(p)) => Some(Message::WindowMoved(p)),
        _ => None,
    }
}

/// First-run window size: 1060 x 900, capped at the monitor size less 60 px (Python `main_window.py`).
fn first_run_size(monitor: Option<Size>) -> Size {
    match monitor {
        Some(m) => Size::new(
            DEFAULT_WINDOW.width.min(m.width - 60.0).max(320.0),
            DEFAULT_WINDOW.height.min(m.height - 60.0).max(240.0),
        ),
        None => DEFAULT_WINDOW,
    }
}

const DEFAULT_WINDOW: Size = Size::new(1060.0, 900.0);

/// Run the iced application (window settings: `exit_on_close_request = false`, saved geometry).
pub fn run(boot: Boot) -> iced::Result {
    let size = boot
        .settings
        .window
        .map(|g| Size::new(g.width, g.height))
        .unwrap_or(first_run_size(None)); // capped to the screen once the window opens
    let position = boot
        .settings
        .window
        .and_then(|g| Some(window::Position::Specific(Point::new(g.x?, g.y?))))
        .unwrap_or_default();
    let slot = Mutex::new(Some(boot));
    iced::application(
        move || {
            let boot = slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .expect("the app boots once");
            App::new(boot)
        },
        App::update,
        App::view,
    )
    .title(App::title)
    .theme(App::theme)
    .subscription(App::subscription)
    .settings(iced::Settings {
        default_text_size: iced::Pixels(13.0),
        antialiasing: true,
        ..Default::default()
    })
    .window(iced::window::Settings {
        size,
        position,
        min_size: Some(Size::new(640.0, 480.0)),
        exit_on_close_request: false,
        ..Default::default()
    })
    .run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_presets_per_mode() {
        let lsb = App::filter_presets("lsb");
        assert_eq!(lsb[0], ("1.8k".to_owned(), -1850, -50));
        let usb = App::filter_presets("digu");
        assert_eq!(usb[3], ("3.0k".to_owned(), 50, 3050));
        let cw = App::filter_presets("cw");
        assert_eq!(cw[1], ("500".to_owned(), 450, 950));
        let am = App::filter_presets("am");
        assert_eq!(
            am.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(),
            ["4k", "6k", "9k", "12k"]
        );
        assert_eq!(am[0].1, -2000);
    }

    #[test]
    fn bands_modes_and_power() {
        assert_eq!(App::band_of(7_074_000).map(|b| b.0), Some("40"));
        assert_eq!(App::band_of(8_000_000), None);
        assert_eq!(mode_label("nfm"), "FM");
        assert_eq!(mode_label("xyz"), "XYZ");
        assert_eq!(power_text(10), "1.1 W");
        assert_eq!(power_text(100), "10.0 W");
    }

    #[test]
    fn typed_frequencies() {
        assert_eq!(parse_mhz("14.074"), Some(14_074_000));
        assert_eq!(parse_mhz(" 7,1 "), Some(7_100_000));
        assert_eq!(parse_mhz("abc"), None);
    }

    #[test]
    fn ptt_key_names_and_reserved_keys() {
        assert_eq!(
            key_name(&Key::Named(Named::Space)).as_deref(),
            Some("Space")
        );
        assert_eq!(key_name(&Key::Named(Named::F5)).as_deref(), Some("F5"));
        assert_eq!(key_name(&Key::Character("q".into())).as_deref(), Some("Q"));
        for k in [
            "ArrowLeft",
            "ArrowRight",
            "Escape",
            "F11",
            "Tab",
            "Shift",
            "Control",
            "",
        ] {
            assert!(!usable_ptt_key(k), "{k}");
        }
        assert!(usable_ptt_key("Space") && usable_ptt_key("F5") && usable_ptt_key("Q"));
    }

    #[test]
    fn pairing_name_is_sanitised_and_short() {
        let n = pair_name("my_host!name.example.with.a.very.long.suffix");
        assert!(n.len() <= 32);
        assert!(n.starts_with("x6100-tci-remote on my-host-name"));
        assert!(n.chars().all(|c| c.is_alphanumeric() || " .-".contains(c)));
    }

    #[test]
    fn json_truthiness_like_python() {
        use serde_json::json;
        assert!(json_truthy(Some(&json!(1))) && json_truthy(Some(&json!(true))));
        assert!(
            !json_truthy(Some(&json!(0))) && !json_truthy(None) && !json_truthy(Some(&json!("")))
        );
    }

    // ---- the app against the built-in fake radio (port of test_gui_smoke.py) ----------------------------------

    use crate::audio::RxFeed;
    use tokio::sync::mpsc::UnboundedReceiver;
    use crate::ipc;
    use x6100_core::fakeradio;

    struct Env {
        app: App,
        rx: UnboundedReceiver<WorkerEvent>,
        dir: PathBuf,
        /// Own fake servers ([`env_fake`]) so a test can look at what the radio received.
        fake: Option<Fake>,
    }

    struct Fake {
        radio: fakeradio::FakeRadio,
        panel: fakeradio::FakePanel,
        _servers: (fakeradio::FakeServer, fakeradio::FakeServer),
        rt: tokio::runtime::Runtime,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            self.app.shutdown();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Env {
        /// Pump worker events into the app until `done` holds (panics after 10 s).
        fn until(&mut self, what: &str, done: impl Fn(&App) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done(&self.app) {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                match self.rx.try_recv() {
                    Ok(ev) => {
                        let _ = self.app.update(Message::Worker(ev));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        }

        /// Pump events for a while.
        fn settle(&mut self, ms: u64) {
            let end = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < end {
                match self.rx.try_recv() {
                    Ok(ev) => {
                        let _ = self.app.update(Message::Worker(ev));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        }

        fn send(&mut self, m: Message) {
            let _ = self.app.update(m);
        }

        fn fake(&self) -> &Fake {
            self.fake.as_ref().expect("an env_fake() test")
        }

        fn radio(&self) -> fakeradio::FakeRadioState {
            self.fake().radio.snapshot()
        }
    }

    fn new_app(startup: Startup) -> Env {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "x6100-gui-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let feed = RxFeed::new();
        let (worker, events) = WorkerHandle::spawn(Arc::new(feed.clone())).expect("worker");
        let rx = events.take_receiver().expect("event receiver");
        let mut settings = Settings::default();
        settings.set_choice("rec_dir", &dir.to_string_lossy());
        let boot = Boot {
            worker,
            events,
            rx_audio: RxAudio::new(feed),
            ipc: None,
            settings,
            startup,
        };
        let (mut app, _) = App::new(boot);
        app.settings_file = Some(dir.join("settings.toml")); // never touch the real settings file
        Env { app, rx, dir, fake: None }
    }

    /// The app connected to the demo radio (fake TCI + panel servers on the worker's runtime).
    fn env() -> Env {
        let mut env = new_app(Startup::Demo);
        env.until("the demo radio", |a| {
            a.tci_up && a.state.ready && a.state.freq() > 0
        });
        env
    }

    /// The app connected to fake TCI + panel servers the test can inspect (Python's `env` + `serve_fake_panel`).
    fn env_fake() -> Env {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (radio, tci) = rt.block_on(fakeradio::serve_fake(0, false, "127.0.0.1")).unwrap();
        let (panel, pserver) = rt
            .block_on(fakeradio::serve_fake_panel(radio.clone(), 0, "127.0.0.1"))
            .unwrap();
        // LastRadio with no saved radio: the app starts unconnected
        let mut env = new_app(Startup::LastRadio);
        assert!(!env.app.tci_up && !env.app.panel_up);
        env.app.connect_to(&tci.url(), Some(&pserver.url()));
        env.fake = Some(Fake {
            radio,
            panel,
            _servers: (tci, pserver),
            rt,
        });
        env.until("the fake radio", |a| {
            a.tci_up && a.state.ready && a.state.freq() > 0
        });
        env
    }

    /// A mono 48 kHz 1 kHz tone at 0.5 amplitude (Python `_tone_wav`).
    fn tone_wav(path: &Path, secs: f64) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for i in 0..(48_000.0 * secs) as usize {
            let v = 0.5 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0).sin();
            w.write_sample((v * 32767.0) as i16).unwrap();
        }
        w.finalize().unwrap();
    }

    fn status_text(app: &App) -> String {
        app.status_message.as_ref().map(|m| m.0.clone()).unwrap_or_default()
    }

    fn key_event(pressed: bool, key: Key, repeat: bool) -> Message {
        let physical_key = keyboard::key::Physical::Code(keyboard::key::Code::Space);
        let modifiers = keyboard::Modifiers::default();
        let location = keyboard::Location::Standard;
        Message::Keyboard(if pressed {
            keyboard::Event::KeyPressed {
                modified_key: key.clone(),
                key,
                physical_key,
                location,
                modifiers,
                text: None,
                repeat,
            }
        } else {
            keyboard::Event::KeyReleased {
                modified_key: key.clone(),
                key,
                physical_key,
                location,
                modifiers,
            }
        })
    }

    #[test]
    fn gui_shows_radio_state() {
        let e = env();
        assert_eq!(e.app.freq.freq, e.app.state.freq());
        assert!(!e.app.state.device.is_empty());
        assert!(e.app.connected_wanted);
    }

    #[test]
    fn gui_rapid_tuning_accumulates_and_lock_blocks_it() {
        let mut e = env();
        let base = e.app.state.freq();
        for _ in 0..3 {
            e.send(Message::TuneBy(500));
        }
        assert_eq!(e.app.freq_target.map(|t| t.0), Some(base + 1500));
        assert_eq!(e.app.freq.freq, base + 1500);
        e.until("the radio to follow", |a| a.state.freq() == base + 1500);
        e.send(Message::Lock(true));
        e.until("lock", |a| a.state.lock);
        assert!(e.app.freq.locked);
        let before = e.app.freq.freq;
        e.app.freq_target = None;
        e.send(Message::TuneBy(1000));
        assert_eq!(e.app.freq_target, None);
        assert_eq!(e.app.freq.freq, before);
        e.send(Message::Lock(false));
        e.until("unlock", |a| !a.state.lock);
    }

    #[test]
    fn gui_band_button_tunes() {
        let mut e = env();
        e.send(Message::PickBand("20".into()));
        e.until("20 m", |a| {
            App::band_of(a.state.freq()).map(|b| b.0) == Some("20")
        });
    }

    #[test]
    fn gui_ptt_is_ignored_until_transmit_is_enabled_then_keys_and_unkeys() {
        let mut e = env();
        e.send(Message::PttPressed);
        assert!(!e.app.ptt_on);
        assert_eq!(
            e.app.remote_command(PttAction::On),
            "refused: 'Enable transmit controls' is not ticked in the app"
        );
        e.send(Message::TxEnable(true));
        e.send(Message::PttPressed);
        assert!(e.app.ptt_on && e.app.ptt_mouse);
        e.until("trx on", |a| a.state.trx);
        assert!(e.app.tx_meter.visible && e.app.spectrum.is_transmitting());
        e.send(Message::PttReleased);
        assert!(!e.app.ptt_on);
        e.until("trx off", |a| !a.state.trx);
        assert!(!e.app.tx_meter.visible);
    }

    #[test]
    fn gui_disabling_transmit_controls_unkeys() {
        let mut e = env();
        e.send(Message::TxEnable(true));
        e.send(Message::PttPressed);
        assert!(e.app.ptt_on);
        e.send(Message::TxEnable(false));
        assert!(!e.app.ptt_on);
        e.until("trx off", |a| !a.state.trx);
    }

    #[test]
    fn gui_transmit_time_limit_auto_unkeys() {
        let mut e = env();
        e.send(Message::TxEnable(true));
        e.send(Message::TxLimitChanged(5));
        assert_eq!(e.app.tx_limit_s, 5);
        e.send(Message::PttPressed);
        assert!(e.app.ptt_on);
        e.send(Message::Tick(Instant::now()));
        assert!(e.app.ptt_on);
        e.app.tx_since = Some(Instant::now() - Duration::from_secs(6));
        e.send(Message::Tick(Instant::now()));
        assert!(!e.app.ptt_on);
        assert!(e
            .app
            .status_message
            .as_ref()
            .is_some_and(|m| m.0.contains("Auto-unkeyed")));
    }

    #[test]
    fn gui_focus_loss_unkeys_but_not_a_hotkey_ptt() {
        let mut e = env();
        e.send(Message::TxEnable(true));
        e.send(Message::PttPressed);
        e.send(Message::WindowFocus(false));
        assert!(!e.app.ptt_on);
        e.send(Message::WindowFocus(true));
        assert_eq!(e.app.remote_command(PttAction::Toggle), "ok: transmitting");
        assert!(e.app.ptt_on && e.app.ptt_external);
        e.send(Message::WindowFocus(false));
        assert!(e.app.ptt_on); // keyed by an OS hotkey: stays keyed
        assert_eq!(e.app.remote_command(PttAction::Toggle), "ok: receive");
        assert_eq!(e.app.remote_command(PttAction::Off), "ok: receive");
        assert!(!e.app.ptt_on);
    }

    #[test]
    fn gui_hold_to_talk_key() {
        let mut e = env();
        let space = || Key::Named(Named::Space);
        e.send(key_event(true, space(), false));
        assert!(!e.app.ptt_on && !e.app.space_ptt); // refused: transmit not enabled
        e.send(Message::TxEnable(true));
        e.send(key_event(true, space(), false));
        assert!(e.app.ptt_on && e.app.space_ptt);
        // auto-repeat: release + press in quick succession keeps it keyed
        e.send(key_event(false, space(), false));
        e.send(key_event(true, space(), true));
        std::thread::sleep(PTT_RELEASE_DEBOUNCE + Duration::from_millis(10));
        e.send(Message::PttReleaseTimer);
        assert!(e.app.ptt_on);
        // a real release unkeys after the debounce
        e.send(key_event(false, space(), false));
        assert!(e.app.ptt_on);
        std::thread::sleep(PTT_RELEASE_DEBOUNCE + Duration::from_millis(10));
        e.send(Message::PttReleaseTimer);
        assert!(!e.app.ptt_on && !e.app.space_ptt);
        // a dialog in front: the key does nothing
        e.send(Message::OpenOverlay(Overlay::About));
        e.send(key_event(true, space(), false));
        assert!(!e.app.ptt_on);
        e.send(Message::CloseOverlay);
        // the key can be changed and disabled
        e.send(Message::PttKeyChosen("F5".into()));
        e.send(key_event(true, space(), false));
        assert!(!e.app.ptt_on);
        e.send(key_event(true, Key::Named(Named::F5), false));
        assert!(e.app.ptt_on);
        e.send(Message::PttKeyEnabled(false));
        assert!(!e.app.ptt_on);
        e.send(Message::PttKeyChosen("ArrowLeft".into()));
        assert_eq!(e.app.ptt_key, "F5");
    }

    #[test]
    fn gui_closing_the_window_unkeys() {
        let mut e = env();
        e.send(Message::TxEnable(true));
        e.send(Message::PttPressed);
        assert!(e.app.ptt_on);
        e.app.shutdown();
        assert!(!e.app.ptt_on && e.app.closing);
    }

    #[test]
    fn gui_the_radio_ending_a_transmission_unkeys_the_app() {
        let mut e = env();
        e.send(Message::TxEnable(true));
        e.send(Message::PttPressed);
        e.until("trx on", |a| a.state.trx);
        e.app.tx_since = Some(Instant::now() - Duration::from_secs(2));
        let mut st = (*e.app.state).clone();
        st.trx = false;
        e.send(Message::Worker(WorkerEvent::Changed {
            field: x6100_core::tci::StateField::Trx,
            state: Arc::new(st),
        }));
        assert!(!e.app.ptt_on);
    }

    #[test]
    fn gui_spectrum_flows_and_click_tunes() {
        let mut e = env();
        e.until("spectrum frames", |a| a.spectrum.frames > 1);
        let hz = e.app.state.freq() + 2000;
        e.send(Message::Spectrum(SpectrumEvent::TuneTo(hz)));
        assert_eq!(e.app.freq_target.map(|t| t.0), Some(hz));
        e.send(Message::Spectrum(SpectrumEvent::Step(-1)));
        assert_eq!(e.app.freq_target.map(|t| t.0), Some(hz - e.app.step));
    }

    #[test]
    fn gui_cw_mode_centres_passband_on_the_radios_pitch() {
        let mut e = env();
        e.until("panel state", |a| !a.info.state.is_empty());
        e.send(Message::PickMode("cw".into()));
        e.until("cw", |a| a.state.mode == "cw");
        let pitch = e.app.info.cw_pitch() as f64;
        let (bw, target) = e.app.spectrum.cw_tuner();
        assert_eq!(target, target_hz("cw", pitch));
        assert!(bw.is_some());
        let (lo, hi) = e.app.spectrum.passband().unwrap();
        assert!(((lo + hi) as f64 / 2.0 - target).abs() <= 1.0);
        e.send(Message::PickMode("cwr".into()));
        e.until("cwr", |a| a.state.mode == "cwr");
        assert_eq!(e.app.spectrum.cw_tuner().1, -pitch);
        e.send(Message::PickMode("am".into()));
        e.until("am", |a| a.state.mode == "am");
        let (lo, hi) = e.app.spectrum.passband().unwrap();
        assert_eq!(lo, -hi); // double sideband: both sides of the carrier
        assert_eq!(e.app.spectrum.cw_tuner().0, None);
    }

    #[test]
    fn gui_settings_are_remembered() {
        let mut e = env();
        e.send(Message::ShowGroup {
            key: "transmit".into(),
            on: false,
        });
        assert!(!e.app.group_visible("transmit"));
        e.send(Message::SetTheme("Night red".into()));
        assert_eq!(e.app.theme.name, "Night red");
        e.send(Message::WaterfallScheme("Inferno".into()));
        let saved = Settings::load_from(&e.dir.join("settings.toml"));
        assert!(!saved.flag("show_transmit", true));
        assert_eq!(saved.choice("theme", ""), "Night red");
        assert_eq!(saved.choice("waterfall_scheme", ""), "Inferno");
    }

    #[test]
    fn gui_recording_needs_a_connection_and_writes_a_file() {
        let mut e = env();
        e.send(Message::Record(true));
        assert!(e.app.recording);
        e.settle(600);
        e.send(Message::Tick(Instant::now()));
        e.send(Message::Record(false));
        assert!(!e.app.recording);
        e.send(Message::Worker(WorkerEvent::Status(
            LinkStatus::Disconnected(String::new()),
        )));
        assert!(!e.app.tci_up && !e.app.connected_wanted);
        e.send(Message::Record(true));
        assert!(!e.app.recording);
    }

    // ---- ports of the remaining test_gui_smoke.py cases ---------------------------------------------------------

    #[test]
    fn gui_panel_info_shows_in_window() {
        let mut e = env_fake();
        e.until("spots and CW text", |a| a.info.spots.len() == 5 && !a.cw_text.is_empty());
        let items = e.app.info.status_items();
        let strip: Vec<String> = items.iter().map(|i| format!("{} {}", i.label, i.value)).collect();
        let strip = strip.join(" | ");
        assert!(strip.contains("PWR") && strip.contains("5 W"), "{strip}");
        assert!(e.app.status_strip().is_some());
        assert!(!e.app.show_cw_box()); // LSB: the CW box stays hidden even with text
        e.send(Message::PickMode("cw".into()));
        e.until("cw box", |a| a.show_cw_box());
        e.send(Message::PickMode("usb".into()));
        e.until("no cw box", |a| !a.show_cw_box());
        e.send(Message::PickMode("cw".into()));
        e.until("cw box again", |a| a.show_cw_box());
        assert!(e.app.cw_text.contains("CQ CQ DE"), "{}", e.app.cw_text);
        e.until("band plan", |a| a.info.plan.len() == 4);
        e.send(Message::ShowSpots(false));
        assert!(!e.app.show_spots && !e.app.spectrum.show_spots);
    }

    #[test]
    fn gui_key_buttons_need_pairing_and_atu_tune_needs_tx_enable() {
        let mut e = env_fake();
        e.until("panel up and hello", |a| a.panel_up && !a.info.hello.is_empty());
        assert!(!e.app.paired() && !e.app.atu_tune_enabled());
        e.send(Message::PressKey(RadioKey::Pre)); // unpaired: refused, nothing sent
        e.until("refusal", |a| status_text(a).contains("not paired"));
        let log = e.fake().panel.snapshot().log;
        assert!(!log.iter().any(|m| m.starts_with("key") || m.starts_with("control")), "{log:?}");
        // the real flow: "pair?" (radio shows the code), then the typed code
        e.send(Message::OpenPair);
        assert!(matches!(e.app.overlay, Overlay::Pair { .. }));
        e.send(Message::PairCodeChanged("123456".into()));
        e.send(Message::PairSubmit);
        e.until("operate role", |a| a.paired());
        e.until("paired message", |a| status_text(a).contains("Paired as operate"));
        let log = e.fake().panel.snapshot().log;
        let ask = log.iter().position(|m| m == "pair?").expect("pair? sent");
        assert!(log[ask..].iter().any(|m| m.starts_with("pair 123456")), "{log:?}");
        let url = e.app.panel_url.clone().unwrap();
        assert_eq!(e.app.settings.panel_token(&url), fakeradio::FakePanel::TOKEN);
        let pre_before = e.fake().panel.snapshot().pre;
        e.send(Message::PressKey(RadioKey::Pre));
        let panel = e.fake().panel.clone();
        e.until("PRE pressed and released", |_| {
            let s = panel.snapshot();
            s.keys_pressed == ["PRE"] && s.log.last().is_some_and(|m| m == "control release")
        });
        let log = panel.snapshot().log;
        assert_eq!(&log[log.len() - 3..log.len() - 1], ["key PRE 1", "key PRE 0"]);
        e.until("pre state from the radio", |a| {
            a.info.state.get("pre").and_then(|v| v.as_i64()) == Some((pre_before + 1) % 3)
        });
        assert!(!e.app.atu_tune_enabled()); // transmit controls still off
        e.send(Message::TuneAtu);
        e.settle(150);
        assert!(!panel.snapshot().log.iter().any(|m| m == "key ATU 1"));
        e.send(Message::TxEnable(true));
        assert!(e.app.atu_tune_enabled());
        e.send(Message::TxEnable(false));
        assert!(!e.app.atu_tune_enabled());
    }

    #[test]
    fn gui_os_hotkey_ptt_via_the_command_channel() {
        let mut e = env_fake();
        let name = format!("x6100-test-{}-{}", std::process::id(), e.dir.file_name().unwrap().to_string_lossy());
        let (server, requests) = CommandServer::start(Some(&name), e.fake().rt.handle()).expect("ipc server");
        let mut requests = requests.take_receiver().unwrap();
        // the CLI blocks until the app answers: run it on a thread and pump the app meanwhile
        let mut cli = |e: &mut Env, cmd: &'static str| -> (bool, String) {
            let n = name.clone();
            let t = std::thread::spawn(move || ipc::send_command(cmd, Some(&n), Duration::from_secs(3)));
            while !t.is_finished() {
                match requests.try_recv() {
                    Ok(req) => e.send(Message::Ipc(req)),
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            t.join().unwrap()
        };
        assert_eq!(
            cli(&mut e, "ptt on"),
            (true, "refused: 'Enable transmit controls' is not ticked in the app".to_owned())
        );
        assert!(!e.radio().trx);
        e.send(Message::TxEnable(true));
        e.send(Message::WindowFocus(false)); // the window has lost focus
        assert_eq!(cli(&mut e, "ptt on"), (true, "ok: transmitting".to_owned()));
        let radio = e.fake().radio.clone();
        e.until("trx on", |_| radio.snapshot().trx);
        e.send(Message::WindowFocus(true));
        e.send(Message::WindowFocus(false)); // hotkey PTT stays on
        assert!(e.app.ptt_on && e.radio().trx);
        assert_eq!(cli(&mut e, "ptt toggle"), (true, "ok: receive".to_owned()));
        e.until("trx off", |_| !radio.snapshot().trx);
        assert_eq!(cli(&mut e, "ptt toggle"), (true, "ok: transmitting".to_owned()));
        e.until("trx on", |_| radio.snapshot().trx);
        assert_eq!(cli(&mut e, "ptt off"), (true, "ok: receive".to_owned())); // off always works
        e.until("trx off", |_| !radio.snapshot().trx);
        e.send(Message::WindowFocus(true));
        e.send(Message::PttPressed); // button PTT still drops on focus loss
        e.until("trx on", |_| radio.snapshot().trx);
        e.send(Message::WindowFocus(false));
        e.until("trx off", |_| !radio.snapshot().trx);
        drop(server);
        let (reached, msg) = ipc::send_command("ptt on", Some(&name), Duration::from_secs(1));
        assert!(!reached && msg.contains("not running"), "{msg}");
    }

    #[test]
    fn gui_drive_slider_throttles_and_the_echo_does_not_move_a_held_slider() {
        let mut e = env_fake();
        let radio = e.fake().radio.clone();
        e.send(Message::DriveChanged(30)); // transmit controls off: ignored
        e.settle(100);
        assert!(!radio.snapshot().log.iter().any(|m| m.starts_with("drive")));
        e.send(Message::TxEnable(true));
        let start = radio.snapshot().drive;
        e.send(Message::DriveChanged(start + 7)); // a click / wheel notch: sent at once
        e.until("drive +7", |_| radio.snapshot().drive == start + 7);
        for v in (10..=60).step_by(5) {
            e.send(Message::DriveChanged(v)); // a fast drag: many changes inside the throttle window
        }
        assert!(e.app.drive_pending);
        e.send(Message::DriveTick); // the throttle timer fires: the last value goes out
        e.until("drive 60", |_| radio.snapshot().drive == 60);
        let sent = radio.snapshot().log.iter().filter(|m| m.starts_with("drive")).count();
        assert!(sent < 5, "throttled, not one message per step: {sent}");
        e.send(Message::DriveTick);
        e.until("the radio's echo", |a| a.state.drive == 60);
        assert_eq!(e.app.drive, 60);
        // still held down, long after the last local change: a drive echo must not move the slider
        e.app.drive_local_at = Some(Instant::now() - DRIVE_LOCAL_HOLD * 2);
        let mut st = (*e.app.state).clone();
        st.drive = 20;
        e.send(Message::Worker(WorkerEvent::Changed {
            field: x6100_core::tci::StateField::Drive,
            state: Arc::new(st),
        }));
        assert_eq!(e.app.drive, 60);
        e.send(Message::DriveChanged(61));
        e.send(Message::DriveRelease); // release sends at once
        assert!(!e.app.drive_dragging);
        e.until("drive 61", |_| radio.snapshot().drive == 61);
        // released: the radio's value is shown again
        e.app.drive_local_at = Some(Instant::now() - DRIVE_LOCAL_HOLD * 2);
        let mut st = (*e.app.state).clone();
        st.drive = 25;
        e.send(Message::Worker(WorkerEvent::Changed {
            field: x6100_core::tci::StateField::Drive,
            state: Arc::new(st),
        }));
        assert_eq!(e.app.drive, 25);
    }

    #[test]
    fn gui_cw_clear_stays_cleared() {
        let mut e = env();
        let mut info = (*e.app.info).clone();
        info.cw_text = "CQ CQ DE M7SVA".to_owned();
        e.app.info = Arc::new(info);
        e.app.on_panel_info(InfoKind::Cw);
        assert!(e.app.cw_text.contains("CQ"));
        e.send(Message::ClearCw);
        e.app.on_panel_info(InfoKind::Cw); // the next message must not bring the old text back
        assert!(e.app.cw_text.is_empty() && e.app.info.cw_text.is_empty());
    }

    #[test]
    fn gui_am_passband_is_drawn_on_both_sides() {
        let mut e = env();
        let mut st = (*e.app.state).clone();
        (st.mode, st.filter_lo, st.filter_hi) = ("am".to_owned(), 0, 6000);
        e.app.state = Arc::new(st.clone());
        e.app.refresh("filter");
        assert_eq!(e.app.spectrum.passband(), Some((-6000, 6000)));
        (st.mode, st.filter_lo, st.filter_hi) = ("usb".to_owned(), 300, 2700);
        e.app.state = Arc::new(st);
        e.app.refresh("filter");
        assert_eq!(e.app.spectrum.passband(), Some((300, 2700)));
    }

    #[test]
    fn gui_mode_follows_band_and_segment() {
        let mut e = env();
        // the fake panel's 40 m plan: CW, digital, phone
        e.until("band plan", |a| a.info.plan.len() >= 3);
        let hz = e.app.state.freq();
        e.app.auto_mode(hz, false);
        assert!(e.app.state.mode == "lsb" && e.app.freq.freq == 7_151_000);
        e.send(Message::TuneBy(-131_000)); // 7.020 MHz: CW segment
        e.until("cw", |a| a.state.mode == "cw");
        e.send(Message::TuneBy(30_000)); // 7.050 MHz: digital segment
        e.until("digu", |a| a.state.mode == "digu");
        e.send(Message::TuneBy(-30_000)); // CW again, then a manual choice stays inside it
        e.until("cw again", |a| a.state.mode == "cw");
        e.send(Message::PickMode("usb".into()));
        e.until("usb", |a| a.state.mode == "usb");
        e.send(Message::TuneBy(1000));
        e.until("7.021", |a| a.state.freq() == 7_021_000);
        e.settle(300);
        assert_eq!(e.app.state.mode, "usb"); // same segment: not overridden
        for (band, hz, mode) in [("20", 14_200_000, "usb"), ("80", 3_700_000, "lsb")] {
            e.app.settings.band_memory.insert(band.into(), BandMemory { hz, mode: mode.into() });
        }
        e.send(Message::PickBand("20".into())); // 14.200 MHz: USB; 40 m phone is LSB
        e.until("20 m usb", |a| a.state.mode == "usb" && a.state.freq() == 14_200_000);
        e.send(Message::PickBand("80".into()));
        e.until("80 m lsb", |a| a.state.mode == "lsb" && a.state.freq() == 3_700_000);
        e.send(Message::AutoMode(false));
        e.send(Message::PickMode("usb".into()));
        e.until("usb", |a| a.state.mode == "usb");
        e.app
            .settings
            .band_memory
            .insert("40".into(), BandMemory { hz: 7_100_000, mode: "lsb".into() });
        e.send(Message::PickBand("40".into()));
        // the remembered mode is used with auto mode off
        e.until("40 m lsb", |a| a.state.freq() == 7_100_000 && a.state.mode == "lsb");
    }

    #[test]
    fn gui_reconnect_does_not_switch_the_mode_from_the_previous_sessions_frequency() {
        let mut e = env();
        e.until("band plan", |a| a.info.plan.len() >= 3);
        e.send(Message::PickMode("usb".into())); // not what auto mode would pick on 40 m phone (LSB)
        e.until("usb", |a| a.state.mode == "usb");
        let radio_now = Arc::clone(&e.app.state); // what the radio reports after the reconnect
        // the previous session ended in the CW segment
        let mut old = (*radio_now).clone();
        old.vfo.insert(0, 7_020_000);
        e.app.state = Arc::new(old);
        e.app.auto_key = None; // connect_to
        e.app.status_message = None;
        e.send(Message::Worker(WorkerEvent::Status(LinkStatus::Connected)));
        e.send(Message::Worker(WorkerEvent::Changed {
            field: x6100_core::tci::StateField::Vfo,
            state: radio_now,
        }));
        e.settle(300);
        assert_eq!(e.app.state.mode, "usb", "auto mode changed the mode on the first look");
        assert!(!status_text(&e.app).contains("Mode set"));
    }

    #[test]
    fn gui_playback_transmit_sends_the_file_and_unkeys_itself() {
        let mut e = env_fake();
        let f = e.dir.join("msg.wav");
        tone_wav(&f, 0.4);
        assert!(e.app.load_play_file(&f) && e.app.play_name().contains("msg.wav"));
        assert!(!e.app.play_ready()); // transmit controls are not enabled yet
        e.send(Message::Play);
        assert!(!e.app.ptt_on && e.radio().tx_audio_frames == 0); // refused: nothing on air
        e.send(Message::TxEnable(true));
        assert!(e.app.play_ready());
        e.send(Message::PlayLevel(0.5));
        e.send(Message::Play);
        assert_eq!(e.app.overlay, Overlay::ConfirmPlay); // it goes on air: asked first
        e.send(Message::PlayConfirmed);
        assert!(e.app.ptt_on && e.app.player.is_some() && !e.app.play_ready());
        let radio = e.fake().radio.clone();
        e.until("tx audio", |_| {
            let s = radio.snapshot();
            s.trx && s.tx_audio_frames > 5
        });
        // file + tail played, then it unkeys by itself (the 250 ms tick drives it)
        let deadline = Instant::now() + Duration::from_secs(6);
        while e.app.ptt_on {
            assert!(Instant::now() < deadline, "playback did not unkey");
            e.send(Message::Tick(Instant::now()));
            e.settle(50);
        }
        assert!(e.app.player.is_none());
        e.until("trx off", |_| !radio.snapshot().trx);
        let peak = radio.snapshot().tx_audio_peak;
        assert!(0.2 < peak && peak <= 0.26, "{peak}"); // 0.5 amplitude x 50 % level
        assert!(status_text(&e.app).contains("finished"));
    }

    #[test]
    fn gui_playback_stop_button_and_limits() {
        let mut e = env_fake();
        let f = e.dir.join("long.wav");
        tone_wav(&f, 3.0);
        assert!(e.app.load_play_file(&f));
        e.send(Message::TxEnable(true));
        e.send(Message::Play);
        e.send(Message::PlayConfirmed);
        let radio = e.fake().radio.clone();
        e.until("tx audio", |_| {
            let s = radio.snapshot();
            s.trx && s.tx_audio_frames > 3
        });
        e.send(Message::StopPlayback);
        e.send(Message::Tick(Instant::now()));
        e.until("trx off", |_| !radio.snapshot().trx);
        assert!(e.app.player.is_none() && !e.app.ptt_on && e.app.play_ready());
        // longer than the auto-unkey limit: refused with a warning, nothing keyed
        e.app.tx_limit_s = 1;
        let long2 = e.dir.join("long2.wav");
        tone_wav(&long2, 1.5);
        assert!(e.app.load_play_file(&long2));
        e.send(Message::Play);
        assert!(
            matches!(&e.app.overlay, Overlay::Warning { text, .. } if text.contains("Auto-unkey after")),
            "{:?}",
            e.app.overlay
        );
        assert!(!e.app.ptt_on && e.app.pending_player.is_none());
    }

    #[test]
    fn hidden_protocol_log_keeps_its_lines() {
        let mut e = env();
        e.send(Message::ToggleLog(true));
        e.send(Message::TuneBy(100));
        e.until("log lines", |a| !a.log.is_empty());
        e.send(Message::ToggleLog(false));
        let n = e.app.log.len();
        assert!(n > 0);
        e.send(Message::TuneBy(-100));
        e.settle(200);
        assert_eq!(e.app.log.len(), n); // hidden: no new lines, the old ones stay
        e.send(Message::ToggleLog(true));
        assert_eq!(e.app.log.len(), n);
    }

    #[test]
    fn first_run_window_fits_the_screen() {
        assert_eq!(first_run_size(None), Size::new(1060.0, 900.0));
        assert_eq!(first_run_size(Some(Size::new(1920.0, 1080.0))), Size::new(1060.0, 900.0));
        assert_eq!(first_run_size(Some(Size::new(1366.0, 768.0))), Size::new(1060.0, 708.0));
    }

    #[test]
    fn recording_name_comes_from_the_tuning_when_the_file_opens() {
        let mut e = env();
        e.send(Message::Record(true));
        assert!(e.app.recording);
        e.until("the file to open", |a| a.rx.feed().recording_path().is_some());
        let name = e.app.rx.feed().recording_path().unwrap();
        let name = name.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("x6100_") && name.contains("kHz_LSB") && name.ends_with(".wav"), "{name}");
        e.send(Message::Record(false));
    }
}
