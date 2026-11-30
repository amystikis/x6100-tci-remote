//! A small fake TCI radio + panel server for development, `--demo` and tests (no hardware, no RF).
//! Port of `fakeradio.py`. Owner: B. This is the executable spec of "what the radio sends back after command X".
//!
//! It mimics the initial burst and behaviour seen on a real OpenX6X00 radio: state echoes, a live S-meter,
//! 48 kHz float32 stereo RX audio after `audio_start`, and TX-chrono requests when keyed with TCI audio. The
//! panel fake sends hello/info lines, `t` meter lines, spectrum frames after `panel 1`, junk "JPEG" frames after
//! `screen 1`, and implements pairing (code `123456`), control take/release and the whitelisted key presses.
//!
//! Handles: [`FakeRadio`] / [`FakePanel`] are cheap `Clone` handles over shared state (tests read the logs and
//! counters and may change state, e.g. the VFO, while servers run). [`FakeServer`] owns the accept loop task;
//! dropping it (or `shutdown`) stops the server and all its connections.

// `tci_args![..]` builds a Vec; passing `&tci_args![..]` as `&[Arg]` is intended.

use std::collections::{BTreeMap, HashMap};
use std::f64::consts::PI;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rand::RngExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinSet};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

use crate::spectrum::pack_frame;
use crate::tci::protocol::{format_command, parse_commands, Arg, Command};
use crate::tci::stream::{
    decode_stream, StreamHeader, FORMAT_FLOAT32, STREAM_RX_AUDIO, STREAM_TX_AUDIO, STREAM_TX_CHRONO,
};
use crate::tci_args;

pub const DEFAULT_TCI_PORT: u16 = 50001;
pub const DEFAULT_PANEL_PORT: u16 = 50002;
pub const DEFAULT_HOST: &str = "127.0.0.1";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

type Outbox = mpsc::UnboundedSender<Message>;

/// Observable state of the fake TCI radio (Python attributes of `FakeRadio`).
#[derive(Debug, Clone, PartialEq)]
pub struct FakeRadioState {
    pub listen_only: bool,
    /// {0: 7151000, 1: 7100000}
    pub vfo: BTreeMap<i64, i64>,
    pub mode: String,
    pub filter: (i64, i64),
    pub agc: String,
    pub rit_enable: bool,
    pub rit_offset: i64,
    pub split: bool,
    pub lock: bool,
    pub drive: i64,
    pub trx: bool,
    pub tx_audio_frames: u64,
    /// largest |TX sample| received
    pub tx_audio_peak: f32,
    pub keyed_with_tci: bool,
    /// every text command received (Display of Command)
    pub log: Vec<String>,
}

impl FakeRadioState {
    pub fn new(listen_only: bool) -> Self {
        Self {
            listen_only,
            vfo: BTreeMap::from([(0, 7_151_000), (1, 7_100_000)]),
            mode: "lsb".into(),
            filter: (-3050, -50),
            agc: "off".into(),
            rit_enable: false,
            rit_offset: 0,
            split: false,
            lock: false,
            drive: 24,
            trx: false,
            tx_audio_frames: 0,
            tx_audio_peak: 0.0,
            keyed_with_tci: false,
            log: Vec::new(),
        }
    }

    fn vfo0(&self) -> i64 {
        self.vfo.get(&0).copied().unwrap_or(0)
    }
}

#[derive(Clone)]
pub struct FakeRadio {
    state: Arc<Mutex<FakeRadioState>>,
    /// Every connected TCI client's outgoing queue (for broadcasts).
    clients: Arc<Mutex<HashMap<u64, Outbox>>>,
    next_client: Arc<AtomicU64>,
}

impl std::fmt::Debug for FakeRadio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeRadio").finish_non_exhaustive()
    }
}

impl FakeRadio {
    pub fn new(listen_only: bool) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeRadioState::new(listen_only))),
            clients: Arc::new(Mutex::new(HashMap::new())),
            next_client: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn snapshot(&self) -> FakeRadioState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Mutate the state (e.g. `radio.update(|s| { s.vfo.insert(0, 14_200_000); })`).
    pub fn update<R>(&self, f: impl FnOnce(&mut FakeRadioState) -> R) -> R {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The connect burst of a real OpenX6X00 radio (protocol, device, limits, modulations, state echo, ready).
    pub fn init_burst(&self) -> Vec<String> {
        let s = self.snapshot();
        let f = |name: &str, args: Vec<Arg>| format_command(name, &args);
        let mut out: Vec<String> = [
            "protocol:ExpertSDR3,1.9;",
            "device:OpenX6X00;",
            "receive_only:false;",
            "trx_count:1;",
            "channels_count:1;",
            "vfo_limits:100000,55000000;",
            "if_limits:-48000,48000;",
            "modulations_list:lsb,usb,digl,digu,cw,cwr,am,nfm;",
            "audio_samplerate:48000;",
            "audio_stream_sample_type:float32;",
            "audio_stream_channels:2;",
            "audio_stream_samples:2048;",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        out.extend([
            f("vfo", tci_args![0, 0, s.vfo0()]),
            f("vfo", tci_args![0, 1, s.vfo.get(&1).copied().unwrap_or(0)]),
            f("modulation", tci_args![0, s.mode.as_str()]),
            f("rx_filter_band", tci_args![0, s.filter.0, s.filter.1]),
            f("agc_mode", tci_args![0, s.agc.as_str()]),
            f("rit_enable", tci_args![0, s.rit_enable]),
            f("rit_offset", tci_args![0, s.rit_offset]),
            "rx_enable:0,true;".into(),
            "tx_enable:0,true;".into(),
            f("lock", tci_args![0, s.lock]),
            f("split_enable", tci_args![0, s.split]),
            f("drive", tci_args![0, s.drive]),
            f("trx", tci_args![0, s.trx]),
            "start;".into(),
            "ready;".into(),
        ]);
        out
    }

    /// Apply one received command; returns the replies: `(text, broadcast_to_all)`. Listen-only radios answer
    /// operating commands (vfo, modulation, trx, drive) with the unchanged state, to the sender only.
    /// `audio_start` / `audio_stop` are per connection and handled by the server (they are only logged here).
    pub fn handle_command(&self, cmd: &Command) -> Vec<(String, bool)> {
        let f = |name: &str, args: Vec<Arg>| format_command(name, &args);
        let mut s = lock(&self.state);
        s.log.push(cmd.to_string());
        let n = cmd.name.as_str();
        if s.listen_only && matches!(n, "vfo" | "modulation" | "trx" | "drive") {
            // a listen-only radio answers with the unchanged state
            let reply = match n {
                "vfo" => {
                    let ch = cmd.int(1, 0);
                    f("vfo", tci_args![0, ch, s.vfo.get(&ch).copied().unwrap_or(0)])
                }
                "modulation" => f("modulation", tci_args![0, s.mode.as_str()]),
                "trx" => f("trx", tci_args![0, false]),
                _ => f("drive", tci_args![0, s.drive]),
            };
            return vec![(reply, false)];
        }
        let reply = match n {
            "vfo" => {
                let ch = cmd.int(1, 0);
                s.vfo.insert(ch, cmd.int(2, 0));
                f("vfo", tci_args![0, ch, s.vfo[&ch]])
            }
            "modulation" => {
                s.mode = cmd.str(1, "").to_owned();
                f("modulation", tci_args![0, s.mode.as_str()])
            }
            "rx_filter_band" => {
                s.filter = (cmd.int(1, 0), cmd.int(2, 0));
                f("rx_filter_band", tci_args![0, s.filter.0, s.filter.1])
            }
            "agc_mode" => {
                s.agc = cmd.str(1, "").to_owned();
                f("agc_mode", tci_args![0, s.agc.as_str()])
            }
            "rit_enable" => {
                s.rit_enable = cmd.bool(1, false);
                f("rit_enable", tci_args![0, s.rit_enable])
            }
            "rit_offset" => {
                s.rit_offset = cmd.int(1, 0);
                f("rit_offset", tci_args![0, s.rit_offset])
            }
            "split_enable" => {
                s.split = cmd.bool(1, false);
                f("split_enable", tci_args![0, s.split])
            }
            "lock" => {
                s.lock = cmd.bool(1, false);
                f("lock", tci_args![0, s.lock])
            }
            "drive" => {
                s.drive = if cmd.args.len() > 1 { cmd.int(1, 0) } else { cmd.int(0, 0) };
                f("drive", tci_args![0, s.drive])
            }
            "trx" => {
                s.trx = cmd.bool(1, false);
                s.keyed_with_tci = s.trx && cmd.str(2, "") == "tci";
                f("trx", tci_args![0, s.trx])
            }
            _ => return Vec::new(),
        };
        vec![(reply, true)]
    }

    fn broadcast(&self, text: &str) {
        lock(&self.clients).retain(|_, tx| tx.send(Message::text(text)).is_ok());
    }

    fn on_tx_binary(&self, frame: &[u8]) -> bool {
        let Ok((header, samples)) = decode_stream(frame) else {
            return false; // Python's handler dies on an undecodable frame
        };
        if header.stream_type == STREAM_TX_AUDIO {
            let peak = samples.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            self.update(|s| {
                s.tx_audio_frames += 1;
                if !samples.is_empty() {
                    s.tx_audio_peak = s.tx_audio_peak.max(peak);
                }
            });
        }
        true
    }

    /// One TCI client connection.
    async fn handler(self, stream: TcpStream) {
        let Some((out, mut incoming, mut tasks)) = accept(stream).await else { return };
        let id = self.next_client.fetch_add(1, Ordering::Relaxed);
        lock(&self.clients).insert(id, out.clone());
        for m in self.init_burst() {
            let _ = out.send(Message::text(m));
        }
        let audio_on = Arc::new(AtomicBool::new(false));
        tasks.spawn(self.clone().audio_loop(out.clone(), audio_on.clone()));
        tasks.spawn(smeter_loop(out.clone()));

        while let Some(Ok(msg)) = incoming.next().await {
            match msg {
                Message::Text(text) => {
                    for cmd in parse_commands(text.as_str()) {
                        for (reply, to_all) in self.handle_command(&cmd) {
                            if to_all {
                                self.broadcast(&reply);
                            } else {
                                let _ = out.send(Message::text(reply));
                            }
                        }
                        match cmd.name.as_str() {
                            "audio_start" => audio_on.store(true, Ordering::Relaxed),
                            "audio_stop" => audio_on.store(false, Ordering::Relaxed),
                            _ => {}
                        }
                    }
                }
                Message::Binary(frame) if !self.on_tx_binary(&frame) => break,
                // keep reading: the next read flushes tungstenite's queued close reply, then the stream ends
                _ => {}
            }
        }
        lock(&self.clients).remove(&id);
        drop(tasks); // aborts the writer and the loops
    }

    async fn audio_loop(self, out: Outbox, audio_on: Arc<AtomicBool>) {
        let mut phase = 0.0f64;
        let step = 2.0 * PI * 440.0 / 48000.0;
        let mut tick = interval(Duration::from_secs_f64(2048.0 / 2.0 / 48000.0)); // 1024 stereo frames per packet
        loop {
            tick.tick().await;
            if audio_on.load(Ordering::Relaxed) {
                let header = StreamHeader {
                    sample_rate: 48000,
                    format: FORMAT_FLOAT32,
                    length: 2048,
                    stream_type: STREAM_RX_AUDIO,
                    ..Default::default()
                };
                let mut frame = header.pack().to_vec();
                frame.reserve(2048 * 4);
                for k in 0..1024 {
                    let v = (0.2 * (phase + step * f64::from(k)).sin()) as f32;
                    let b = v.to_le_bytes();
                    frame.extend_from_slice(&b);
                    frame.extend_from_slice(&b);
                }
                phase = (phase + step * 1024.0) % (2.0 * PI);
                if out.send(Message::binary(frame)).is_err() {
                    return;
                }
            }
            let (trx, keyed_with_tci) = self.update(|s| (s.trx, s.keyed_with_tci));
            if trx && keyed_with_tci {
                let header = StreamHeader {
                    sample_rate: 48000,
                    format: FORMAT_FLOAT32,
                    length: 2048,
                    stream_type: STREAM_TX_CHRONO,
                    ..Default::default()
                };
                let mut frame = header.pack().to_vec();
                frame.resize(frame.len() + 2048 * 4, 0);
                if out.send(Message::binary(frame)).is_err() {
                    return;
                }
            }
        }
    }
}

async fn smeter_loop(out: Outbox) {
    let mut tick = interval(Duration::from_millis(100));
    loop {
        tick.tick().await;
        let dbm = -90 + rand::rng().random_range(-4..=4);
        if out.send(Message::text(format_command("rx_smeter", &tci_args![0, 0, dbm]))).is_err() {
            return;
        }
    }
}

/// A sleep-paced interval whose first tick is one period from now (like Python's `while True: sleep(p)`).
fn interval(period: Duration) -> tokio::time::Interval {
    let mut i = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    i
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default().max_message_size(None).max_frame_size(None)
}

type Incoming = futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<TcpStream>>;

/// Websocket handshake; spawns the writer task that drains the returned outbox into the socket. The returned
/// `JoinSet` owns the connection's tasks: dropping it stops them.
async fn accept(stream: TcpStream) -> Option<(Outbox, Incoming, JoinSet<()>)> {
    let ws = match tokio_tungstenite::accept_async_with_config(stream, Some(ws_config())).await {
        Ok(ws) => ws,
        Err(e) => {
            tracing::debug!("fake radio: handshake failed: {e}");
            return None;
        }
    };
    let (mut sink, incoming) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        while let Some(m) = rx.recv().await {
            if sink.send(m).await.is_err() {
                return;
            }
        }
    });
    Some((tx, incoming, tasks))
}

/// Accept loop: one task per connection, all owned by the loop's `JoinSet` (aborted with it).
fn spawn_server<F, Fut>(listener: TcpListener, handle: F) -> tokio::task::JoinHandle<()>
where
    F: Fn(TcpStream) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut conns = JoinSet::new();
        loop {
            while conns.try_join_next().is_some() {}
            match listener.accept().await {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    conns.spawn(handle(stream));
                }
                Err(e) => {
                    tracing::warn!("fake radio: accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct FakePanelState {
    pub log: Vec<String>,
    /// set by `pair?`
    pub code_shown: bool,
    /// keys honoured while paired and holding control
    pub keys_pressed: Vec<String>,
    pub seq: u32,
    pub pre: i64,
    pub atu: i64,
    pub vfo_b: i64,
}

impl Default for FakePanelState {
    fn default() -> Self {
        Self { log: Vec::new(), code_shown: false, keys_pressed: Vec::new(), seq: 0, pre: 1, atu: 1, vfo_b: 0 }
    }
}

/// Fake of the radio's panel server (port 50002): hello lines, `t` meter lines and, after `panel 1`, spectrum
/// frames centred on the fake radio's VFO. `screen 1` sends junk 'JPEG' frames.
#[derive(Clone)]
pub struct FakePanel {
    radio: FakeRadio,
    state: Arc<Mutex<FakePanelState>>,
}

impl std::fmt::Debug for FakePanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakePanel").finish_non_exhaustive()
    }
}

/// Per-connection panel session (`sess` in Python).
struct PanelSession {
    operate: bool,
    control: bool,
}

impl FakePanel {
    pub const SPAN: u32 = 100_000;
    pub const NBINS: usize = 1024;
    pub const FPS: u32 = 14;
    /// seconds between spot lists, as on the real radio
    pub const SPOT_PERIOD_S: f64 = 15.0;
    pub const PAIR_CODE: &'static str = "123456";
    pub const TOKEN: &'static str = "0123456789abcdef0123456789abcdef";
    /// `bands` line payload (compact JSON, as Python's `json.dumps(BANDS, separators=(",", ":"))`).
    pub const BANDS_JSON: &'static str = r#"[{"n":"80m","a":3500000,"b":3800000},{"n":"40m","a":7000000,"b":7300000},{"n":"20m","a":14000000,"b":14350000}]"#;
    /// `plan` line payload: `[start, end, kind]`.
    pub const PLAN_JSON: &'static str =
        r#"[[7000000,7040000,0],[7040000,7060000,1],[7060000,7200000,2],[7200000,7300000,3]]"#;
    /// `spots` line payload.
    pub const SPOTS_JSON: &'static str = concat!(
        r#"[{"f":7146000,"c":"DL1ABC","m":"SSB","a":2,"s":"G4XYZ-#","k":"CQ DX","al":0},"#,
        r#"{"f":7150400,"c":"AC4WW","m":"CW","a":0,"s":"WB6BEE-#","k":"POTA US-9774 CW","al":0},"#,
        r#"{"f":7150900,"c":"SP9XYZ","m":"SSB","a":25,"s":"DK0ABC","k":"","al":0},"#,
        r#"{"f":7158000,"c":"K1TTT","m":"SSB","a":5,"s":"N2AB","k":"SOTA W1/HA-001","al":1},"#,
        r#"{"f":7043000,"c":"EA8ZZ","m":"FT8","a":1,"s":"EA4A","k":"","al":0}]"#
    );
    /// Fixed carriers `(Hz, level, width in bins)`; they move when the fake VFO is retuned. The last one is a CW
    /// signal 70 Hz above the 700 Hz pitch (VFO + 700).
    pub const CARRIERS: [(i64, f64, f64); 5] = [
        (7_146_500, 30.0, 14.0),
        (7_153_200, 22.0, 10.0),
        (7_160_000, 38.0, 3.0),
        (7_141_000, 16.0, 25.0),
        (7_151_770, 34.0, 3.0),
    ];

    pub fn new(radio: FakeRadio) -> Self {
        Self { radio, state: Arc::new(Mutex::new(FakePanelState::default())) }
    }

    pub fn radio(&self) -> &FakeRadio {
        &self.radio
    }

    pub fn snapshot(&self) -> FakePanelState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update<R>(&self, f: impl FnOnce(&mut FakePanelState) -> R) -> R {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Noise around 142 plus fixed carriers (incl. a CW signal 70 Hz above VFO + 700 Hz pitch).
    pub fn spectrum_bins(&self, center: i64) -> Vec<u8> {
        let mut rng = rand::rng();
        let mut normal = || {
            // Box-Muller: N(0, 1)
            let u1: f64 = 1.0 - rng.random::<f64>();
            let u2: f64 = rng.random::<f64>();
            (-2.0 * u1.ln()).sqrt() * (2.0 * PI * u2).cos()
        };
        let mut bins: Vec<f64> = (0..Self::NBINS).map(|_| 142.0 + 3.0 * normal()).collect();
        let hz_per_bin = f64::from(Self::SPAN) / Self::NBINS as f64;
        let start = center as f64 - f64::from(Self::SPAN) / 2.0;
        let mut rng = rand::rng();
        for (f, level, width) in Self::CARRIERS {
            let idx = (f as f64 - start) / hz_per_bin;
            if -50.0 < idx && idx < Self::NBINS as f64 + 50.0 {
                let gain = 0.7 + 0.3 * rng.random::<f64>();
                for (x, b) in bins.iter_mut().enumerate() {
                    let d = (x as f64 - idx) / (width / 2.0);
                    *b += level * (-d * d).exp() * gain;
                }
            }
        }
        bins.into_iter().map(|b| b.clamp(0.0, 255.0) as u8).collect()
    }

    pub fn state_line(&self) -> String {
        let freq = self.radio.snapshot().vfo0();
        let s = self.snapshot();
        format!(
            "state {{\"freq\":{freq},\"mode\":0,\"flo\":50,\"fhi\":3050,\"pre\":{},\"att\":0,\"nb\":0,\"nr\":1,\
             \"sql\":0,\"rfg\":70,\"vol\":20,\"pwr\":5.0,\"step\":500,\"zoom\":4,\"vfo\":{},\"atu\":{},\"bat\":76,\
             \"tx\":0,\"lock\":0}}",
            s.pre, s.vfo_b, s.atu
        )
    }

    /// bands, plan, state, ft8, cw, spots lines sent on connect.
    pub fn info_lines(&self) -> Vec<String> {
        vec![
            format!("bands {}", Self::BANDS_JSON),
            format!("plan {}", Self::PLAN_JSON),
            self.state_line(),
            r#"ft8 {"open":1,"tx":0,"next":"","logged":""}"#.to_owned(),
            format!("cw {}", json_str("CQ CQ DE ")),
            format!("spots {}", Self::SPOTS_JSON),
        ]
    }

    /// Auth, pairing, control and key presses, like the real radio's panel server (format inferred).
    fn handle_control(&self, msg: &str, sess: &mut PanelSession) -> Vec<String> {
        let parts: Vec<&str> = msg.split_whitespace().collect();
        let mut out = Vec::new();
        if msg.starts_with("auth ") && parts.get(1) == Some(&Self::TOKEN) {
            sess.operate = true;
            out.push("role operate 1 tester".to_owned());
        } else if msg == "pair?" {
            self.update(|s| s.code_shown = true);
        } else if msg.starts_with("pair ")
            && parts.len() >= 3
            && parts[1] == Self::PAIR_CODE
            && self.snapshot().code_shown
        {
            sess.operate = true;
            out.push(format!("paired operate {}", Self::TOKEN));
            out.push(format!("role operate 1 {}", parts[2..].join(" ")));
        } else if msg == "control take" && sess.operate {
            sess.control = true;
            out.push("ctl me 1".to_owned());
        } else if msg == "control release" {
            sess.control = false;
            out.push("ctl none 0".to_owned());
        } else if msg.starts_with("key ") && parts.len() == 3 && parts[2] == "1" && sess.operate && sess.control {
            self.update(|s| {
                s.keys_pressed.push(parts[1].to_owned());
                match parts[1] {
                    "PRE" => s.pre = (s.pre + 1) % 3,
                    "ATU" => s.atu ^= 1,
                    "AB" => s.vfo_b ^= 1,
                    _ => {}
                }
            });
            out.push(self.state_line());
        }
        out
    }

    async fn spectrum_loop(self, out: Outbox) {
        let mut tick = interval(Duration::from_secs_f64(1.0 / f64::from(Self::FPS)));
        loop {
            tick.tick().await;
            let radio = self.radio.snapshot();
            if radio.trx {
                continue; // the real radio sends no spectrum frames while it transmits
            }
            let seq = self.update(|s| {
                s.seq = s.seq.wrapping_add(1);
                s.seq
            });
            let center = radio.vfo0();
            let frame = pack_frame(u32::try_from(center).unwrap_or(0), Self::SPAN, seq, &self.spectrum_bins(center));
            if out.send(Message::binary(frame)).is_err() {
                return;
            }
        }
    }

    async fn info_loop(out: Outbox) {
        let mut tick = interval(Duration::from_secs_f64(Self::SPOT_PERIOD_S));
        let mut n = 0u64;
        loop {
            tick.tick().await;
            n += 1;
            let spots = Message::text(format!("spots {}", Self::SPOTS_JSON));
            let cw = Message::text(format!("cw {}", json_str(&format!("K1TTT {n} "))));
            if out.send(spots).is_err() || out.send(cw).is_err() {
                return;
            }
        }
    }

    /// `t <power W> <swr> <alc>` about 10 times a second, like the real radio (it sends them also on receive).
    async fn meter_loop(self, out: Outbox) {
        let mut tick = interval(Duration::from_millis(100));
        let mut k: u64 = 0;
        loop {
            tick.tick().await;
            k += 1;
            let (trx, drive) = self.radio.update(|s| (s.trx, s.drive));
            let line = if trx {
                let kf = k as f64;
                let p = (0.1 + 0.099 * drive as f64) * (0.6 + 0.4 * (kf / 4.0).sin().abs());
                format!("t {p:.1} 1.{:02} {:.1}", 5 + k % 3, 4.0 + 3.0 * (kf / 3.0).sin().abs())
            } else {
                "t 0.0 1.00 0.0".to_owned()
            };
            if out.send(Message::text(line)).is_err() {
                return;
            }
        }
    }

    async fn screen_loop(out: Outbox) {
        let mut tick = interval(Duration::from_millis(110));
        loop {
            tick.tick().await;
            let mut frame = vec![32, 3, 224, 1, 0, 0, 0, 0, 255, 216];
            frame.resize(frame.len() + 50_000, 0);
            if out.send(Message::binary(frame)).is_err() {
                return;
            }
        }
    }

    /// One panel client connection.
    async fn handler(self, stream: TcpStream) {
        let Some((out, mut incoming, mut tasks)) = accept(stream).await else { return };
        let mut loops: HashMap<&'static str, AbortHandle> = HashMap::new();
        let mut sess = PanelSession { operate: false, control: false };

        let hello = ["hello OpenX6X00 - fake", "size 800 480", "role view 0 -", "ctl none 0"].map(String::from);
        for line in hello.into_iter().chain(self.info_lines()) {
            let _ = out.send(Message::text(line));
        }
        loops.insert("info", tasks.spawn(Self::info_loop(out.clone())));
        loops.insert("meter", tasks.spawn(self.clone().meter_loop(out.clone())));

        while let Some(Ok(msg)) = incoming.next().await {
            let text = match msg {
                Message::Text(t) => t,
                _ => continue, // incl. Close: the next read flushes the close reply, then the stream ends
            };
            let msg = text.as_str();
            self.update(|s| s.log.push(msg.to_owned()));
            for reply in self.handle_control(msg, &mut sess) {
                let _ = out.send(Message::text(reply));
            }
            let on = msg.split_whitespace().nth(1) == Some("1");
            if msg.starts_with("panel ") {
                if on && !loops.contains_key("panel") {
                    loops.insert("panel", tasks.spawn(self.clone().spectrum_loop(out.clone())));
                } else if !on {
                    if let Some(h) = loops.remove("panel") {
                        h.abort();
                    }
                }
            } else if msg.starts_with("screen ") {
                if on && !loops.contains_key("screen") {
                    loops.insert("screen", tasks.spawn(Self::screen_loop(out.clone())));
                } else if !on {
                    if let Some(h) = loops.remove("screen") {
                        h.abort();
                    }
                }
            }
        }
        drop(tasks); // aborts the writer and the loops
    }
}

/// `json.dumps(text)` for a plain string.
fn json_str(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned())
}

/// A running fake server. Dropping it stops it.
#[derive(Debug)]
pub struct FakeServer {
    pub addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl FakeServer {
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// `ws://<addr>/`
    pub fn url(&self) -> String {
        format!("ws://{}/", self.addr)
    }

    pub fn shutdown(self) {}

    /// Run until the server task ends (it only ends when aborted, i.e. effectively forever).
    pub async fn serve_forever(mut self) {
        let _ = (&mut self.task).await;
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start the fake TCI server (`port` 0 picks a free port). Must be called inside a tokio runtime.
pub async fn serve_fake(port: u16, listen_only: bool, host: &str) -> std::io::Result<(FakeRadio, FakeServer)> {
    let radio = FakeRadio::new(listen_only);
    let listener = TcpListener::bind((host, port)).await?;
    let addr = listener.local_addr()?;
    let r = radio.clone();
    let task = spawn_server(listener, move |stream| r.clone().handler(stream));
    Ok((radio, FakeServer { addr, task }))
}

/// Start the fake panel server for `radio`.
pub async fn serve_fake_panel(radio: FakeRadio, port: u16, host: &str) -> std::io::Result<(FakePanel, FakeServer)> {
    let panel = FakePanel::new(radio);
    let listener = TcpListener::bind((host, port)).await?;
    let addr = listener.local_addr()?;
    let p = panel.clone();
    let task = spawn_server(listener, move |stream| p.clone().handler(stream));
    Ok((panel, FakeServer { addr, task }))
}

/// CLI of the `fakeradio` binary.
#[derive(Debug, Clone, clap::Parser)]
#[command(name = "fakeradio", about = "A small fake TCI radio for development and tests (no hardware, no RF)")]
pub struct FakeArgs {
    #[arg(long, default_value_t = DEFAULT_TCI_PORT)]
    pub port: u16,
    #[arg(long, default_value = DEFAULT_HOST)]
    pub host: String,
    /// spectrum server port (-1 to disable)
    #[arg(long, default_value_t = DEFAULT_PANEL_PORT as i32, allow_hyphen_values = true)]
    pub panel_port: i32,
    #[arg(long)]
    pub listen_only: bool,
}

/// Run both servers until the process is interrupted, printing their URLs like the Python version.
pub async fn run_cli(args: FakeArgs) -> std::io::Result<()> {
    let (radio, server) = serve_fake(args.port, args.listen_only, &args.host).await?;
    let mode = if args.listen_only { "listen-only" } else { "operate" };
    println!("fake TCI radio on ws://{}:{}/ ({mode})", args.host, server.port());
    let _panel = if args.panel_port >= 0 {
        let port = u16::try_from(args.panel_port)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "--panel-port out of range"))?;
        let (panel, panel_server) = serve_fake_panel(radio, port, &args.host).await?;
        println!("fake panel (spectrum) on ws://{}:{}/", args.host, panel_server.port());
        Some((panel, panel_server))
    } else {
        None
    };
    server.serve_forever().await;
    Ok(())
}
