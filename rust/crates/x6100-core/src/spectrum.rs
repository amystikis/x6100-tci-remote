//! Spectrum feed + control channel of the OpenX6X00 panel server (WebSocket port 50002). Port of `spectrum.py`.
//! Owner: C.
//!
//! SAFETY BOUNDARY: every string sent to the panel socket goes through one private send function that rejects
//! anything [`is_allowed`] does not accept. The allowlist is exactly: `screen 0`, `panel 1`, `ping 1`,
//! `control take`, `control release`, `pair?`, `key (PRE|AB|VM|FST|ATU) [01]`, `auth <16..128 hex>`,
//! `pair <6 digits> <1..32 of [A-Za-z0-9 ._-]>` (full-string matches). There is deliberately **no** public raw
//! send: POWER, PTT or any other key can never be sent over this channel.
//!
//! Frame: `u16 magic=0xFFFF | u16 nbins | u32 centre Hz | u32 span Hz | u32 seq | nbins x u8` (little endian).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use tokio::sync::{mpsc, Notify};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

use crate::panelinfo::{InfoKind, PanelInfo};

pub const PANEL_PORT: u16 = 50002;
pub const MAGIC: u16 = 0xFFFF;
pub const HEADER_SIZE: usize = 16;
pub const ALLOWED_COMMANDS: [&str; 6] = [
    "screen 0",
    "panel 1",
    "ping 1",
    "control take",
    "control release",
    "pair?",
];
/// The only radio keys this app will ever press.
pub const KEY_NAMES: [&str; 5] = ["PRE", "AB", "VM", "FST", "ATU"];
pub const DEFAULT_KEEPALIVE: Duration = Duration::from_secs(15);
pub const DEFAULT_HOLD: Duration = Duration::from_millis(120);

const OPEN_TIMEOUT: Duration = Duration::from_secs(6);
/// websocket-level ping interval and pong timeout (Python `websockets` ping_interval / ping_timeout).
const WS_PING_INTERVAL: Duration = Duration::from_secs(20);
const WS_PING_TIMEOUT: Duration = Duration::from_secs(20);
/// How long `run` waits for the server to answer a close frame sent by [`PanelClient::close`].
const CLOSE_TIMEOUT: Duration = Duration::from_secs(4);
const CONTROL_DENIED: &str = "This app is not paired with the radio, so it may only watch. Use Pair...";

/// The five whitelisted radio keys (typed, so callers cannot even name another key).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RadioKey {
    Pre,
    Ab,
    Vm,
    Fst,
    Atu,
}

impl RadioKey {
    pub const ALL: [RadioKey; 5] = [RadioKey::Pre, RadioKey::Ab, RadioKey::Vm, RadioKey::Fst, RadioKey::Atu];

    /// "PRE", "AB", "VM", "FST", "ATU".
    pub fn as_str(self) -> &'static str {
        match self {
            RadioKey::Pre => "PRE",
            RadioKey::Ab => "AB",
            RadioKey::Vm => "VM",
            RadioKey::Fst => "FST",
            RadioKey::Atu => "ATU",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }
}

impl std::fmt::Display for RadioKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Full-string patterns of the parameterised commands. ASCII classes only (`[0-9]`, not Unicode `\d`), so this
/// is at least as strict as the Python allowlist.
static ALLOWED_RE: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        Regex::new(&format!(r"\Akey ({}) [01]\z", KEY_NAMES.join("|"))).expect("key regex"),
        Regex::new(r"\Aauth [0-9a-fA-F]{16,128}\z").expect("auth regex"),
        Regex::new(r"\Apair [0-9]{6} [A-Za-z0-9 ._-]{1,32}\z").expect("pair regex"),
    ]
});
static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[0-9a-fA-F]{16,128}\z").expect("token regex"));

/// True if `text` may be sent to the panel server (see module docs).
pub fn is_allowed(text: &str) -> bool {
    ALLOWED_COMMANDS.contains(&text) || ALLOWED_RE.iter().any(|r| r.is_match(text))
}

/// A token is 16..128 hex digits.
pub fn is_valid_token(token: &str) -> bool {
    TOKEN_RE.is_match(token)
}

/// THE gate: the only place an outbound panel message is built. Everything sent to the panel socket comes from
/// here, so nothing can bypass [`is_allowed`].
fn checked_message(text: &str) -> Result<Message, PanelError> {
    if !is_allowed(text) {
        return Err(PanelError::NotAllowed(text.to_owned()));
    }
    Ok(Message::text(text))
}

#[derive(Debug, thiserror::Error)]
pub enum PanelError {
    /// The radio does not let this app operate it (not paired, or not allowed).
    #[error("{0}")]
    ControlDenied(String),
    #[error("refusing to send {0:?} to the panel server")]
    NotAllowed(String),
    #[error("websocket: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("timed out opening the connection")]
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpectrumFrame {
    pub center_hz: u32,
    pub span_hz: u32,
    pub seq: u32,
    /// low frequency first
    pub bins: Vec<u8>,
}

impl SpectrumFrame {
    pub fn new(center_hz: u32, span_hz: u32, seq: u32, bins: Vec<u8>) -> Self {
        SpectrumFrame {
            center_hz,
            span_hz,
            seq,
            bins,
        }
    }

    pub fn hz_per_bin(&self) -> f64 {
        f64::from(self.span_hz) / self.bins.len().max(1) as f64
    }

    /// Frequency of a (fractional) bin index.
    pub fn freq_at(&self, index: f64) -> f64 {
        f64::from(self.center_hz) - f64::from(self.span_hz) / 2.0 + index * self.hz_per_bin()
    }
}

/// The frame, or `None` if `data` is not a spectrum frame (e.g. a JPEG screen frame).
pub fn parse_frame(data: &[u8]) -> Option<SpectrumFrame> {
    if data.len() < HEADER_SIZE {
        return None;
    }
    let u16_at = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    let (magic, nbins) = (u16_at(0), usize::from(u16_at(2)));
    let (center, span, seq) = (u32_at(4), u32_at(8), u32_at(12));
    if magic != MAGIC || nbins == 0 || data.len() != HEADER_SIZE + nbins || span == 0 {
        return None;
    }
    Some(SpectrumFrame {
        center_hz: center,
        span_hz: span,
        seq,
        bins: data[HEADER_SIZE..].to_vec(),
    })
}

/// Build a frame (used by the fake radio and tests). At most 65535 bins (the header field is a u16).
pub fn pack_frame(center_hz: u32, span_hz: u32, seq: u32, bins: &[u8]) -> Vec<u8> {
    let bins = &bins[..bins.len().min(usize::from(u16::MAX))];
    let mut out = Vec::with_capacity(HEADER_SIZE + bins.len());
    out.extend_from_slice(&MAGIC.to_le_bytes());
    out.extend_from_slice(&(bins.len() as u16).to_le_bytes());
    out.extend_from_slice(&center_hz.to_le_bytes());
    out.extend_from_slice(&span_hz.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(bins);
    out
}

#[derive(Debug, Clone)]
pub enum PanelEvent {
    /// After the subscription commands were sent.
    Open,
    Frame(Arc<SpectrumFrame>),
    /// A descriptive line was applied to the shared [`PanelInfo`].
    Info(InfoKind),
    /// Reply to `pair`: (role, key if the reply held a valid token).
    Paired {
        role: String,
        key: Option<String>,
    },
}

pub type PanelEventHandler = Arc<dyn Fn(PanelEvent) + Send + Sync>;

/// What goes to the socket task. Only `Checked` messages (built by [`checked_message`]) carry panel text; `Close`
/// carries none.
enum Outgoing {
    Checked(Message),
    Close,
}

struct Inner {
    url: String,
    keepalive: Mutex<Duration>,
    /// validated
    token: Option<String>,
    info: Arc<Mutex<PanelInfo>>,
    handler: Mutex<Option<PanelEventHandler>>,
    /// Some while connected.
    outgoing: Mutex<Option<mpsc::UnboundedSender<Outgoing>>>,
    /// Woken when `run` returns (lets [`PanelClient::close`] wait until everything queued was written).
    finished: Notify,
    frames: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Cheap `Clone` handle like [`crate::tci::TciClient`]: one task runs [`PanelClient::run`], others call the
/// methods. On connect `run` sends `auth <token>` (if a valid token was given), `screen 0`, `panel 1`, emits
/// `Open`, then a `ping 1` every `keepalive`.
#[derive(Clone)]
pub struct PanelClient {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for PanelClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PanelClient")
            .field("url", &self.inner.url)
            .finish_non_exhaustive()
    }
}

/// Clears the outgoing sender when `run` ends (also when its future is dropped).
struct ConnectionGuard<'a>(&'a Inner);

impl Drop for ConnectionGuard<'_> {
    fn drop(&mut self) {
        *lock(&self.0.outgoing) = None;
        self.0.finished.notify_waiters();
    }
}

/// Makes sure a pressed key is released and control handed back, even if [`PanelClient::press`] is cancelled
/// part-way (the Python `try/finally` only covered the hold; this also covers the wait after `control take`).
struct KeyReleaseGuard<'a> {
    client: &'a PanelClient,
    key: RadioKey,
    key_down_sent: bool,
    key_up_sent: bool,
    released: bool,
}

impl Drop for KeyReleaseGuard<'_> {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        if self.key_down_sent && !self.key_up_sent {
            let _ = self.client.enqueue(&format!("key {} 0", self.key.as_str()));
        }
        let _ = self.client.enqueue("control release");
    }
}

impl PanelClient {
    /// `info`: shared decoded state (the worker keeps one across reconnects of the same radio); `None` makes a
    /// fresh one. An invalid `token` is ignored.
    pub fn new(url: impl Into<String>, info: Option<Arc<Mutex<PanelInfo>>>, token: Option<&str>) -> Self {
        let token = token.filter(|t| is_valid_token(t)).map(str::to_owned);
        PanelClient {
            inner: Arc::new(Inner {
                url: url.into(),
                keepalive: Mutex::new(DEFAULT_KEEPALIVE),
                token,
                info: info.unwrap_or_default(),
                handler: Mutex::new(None),
                outgoing: Mutex::new(None),
                finished: Notify::new(),
                frames: AtomicU64::new(0),
            }),
        }
    }

    pub fn with_keepalive(self, keepalive: Duration) -> Self {
        *lock(&self.inner.keepalive) = keepalive;
        self
    }

    pub fn url(&self) -> &str {
        &self.inner.url
    }

    pub fn info(&self) -> Arc<Mutex<PanelInfo>> {
        Arc::clone(&self.inner.info)
    }

    /// Read the shared info without cloning it.
    pub fn with_info<R>(&self, f: impl FnOnce(&PanelInfo) -> R) -> R {
        f(&lock(&self.inner.info))
    }

    pub fn set_event_handler(&self, handler: Option<PanelEventHandler>) {
        *lock(&self.inner.handler) = handler;
    }

    pub fn frames(&self) -> u64 {
        self.inner.frames.load(Ordering::Relaxed)
    }

    /// The validated token (None if none was given or it was malformed).
    pub fn token(&self) -> Option<String> {
        self.inner.token.clone()
    }

    pub fn is_connected(&self) -> bool {
        lock(&self.inner.outgoing).is_some()
    }

    fn emit(&self, event: PanelEvent) {
        let handler = lock(&self.inner.handler).clone();
        if let Some(h) = handler {
            h(event);
        }
    }

    /// Queue `text` for the socket after the allowlist check. Silent no-op when not connected.
    fn enqueue(&self, text: &str) -> Result<(), PanelError> {
        let msg = checked_message(text)?;
        if let Some(tx) = lock(&self.inner.outgoing).as_ref() {
            let _ = tx.send(Outgoing::Checked(msg));
        }
        Ok(())
    }

    /// Connect and serve until the socket closes.
    pub async fn run(&self) -> Result<(), PanelError> {
        let config = WebSocketConfig::default().max_message_size(None).max_frame_size(None);
        let (ws, _) = tokio::time::timeout(
            OPEN_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(self.inner.url.as_str(), Some(config), true),
        )
        .await
        .map_err(|_| PanelError::Timeout)??;
        let (mut sink, mut stream) = ws.split();

        let (tx, mut rx) = mpsc::unbounded_channel();
        // Messages queued by other tasks before the subscriptions go out after them, as in Python (where nobody
        // could send before `_ws` was set).
        let mut first = Vec::new();
        if let Some(token) = &self.inner.token {
            first.push(checked_message(&format!("auth {token}"))?);
        }
        first.push(checked_message("screen 0")?); // we do not want the JPEG screen mirror
        first.push(checked_message("panel 1")?); // start the spectrum frames
        for msg in first {
            sink.send(msg).await?;
        }
        *lock(&self.inner.outgoing) = Some(tx);
        let _guard = ConnectionGuard(&self.inner);
        self.emit(PanelEvent::Open);

        let keepalive = *lock(&self.inner.keepalive);
        let mut ka = tokio::time::interval_at(Instant::now() + keepalive, keepalive);
        ka.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut ws_ping = tokio::time::interval_at(Instant::now() + WS_PING_INTERVAL, WS_PING_INTERVAL);
        ws_ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut pong_due: Option<Instant> = None;
        let mut close_deadline: Option<Instant> = None;
        let mut outgoing_open = true;

        loop {
            let deadline = close_deadline.or(pong_due);
            tokio::select! {
                msg = stream.next() => match msg {
                    None => return Ok(()),
                    Some(Err(e)) => {
                        use tokio_tungstenite::tungstenite::Error as E;
                        return match e {
                            E::ConnectionClosed | E::AlreadyClosed => Ok(()),
                            e if close_deadline.is_some() => {
                                tracing::debug!("panel socket error while closing: {e}");
                                Ok(())
                            }
                            e => Err(e.into()),
                        };
                    }
                    Some(Ok(Message::Text(text))) => self.handle_text(text.as_str()),
                    Some(Ok(Message::Binary(data))) => {
                        if let Some(frame) = parse_frame(&data) {
                            self.inner.frames.fetch_add(1, Ordering::Relaxed);
                            self.emit(PanelEvent::Frame(Arc::new(frame)));
                        }
                    }
                    Some(Ok(Message::Pong(_))) => pong_due = None,
                    Some(Ok(_)) => {}
                },
                out = rx.recv(), if outgoing_open => match out {
                    Some(Outgoing::Checked(msg)) => sink.send(msg).await?,
                    Some(Outgoing::Close) | None => {
                        outgoing_open = false;
                        rx.close();
                        if close_deadline.is_none() {
                            close_deadline = Some(Instant::now() + CLOSE_TIMEOUT);
                            *lock(&self.inner.outgoing) = None;
                            if let Err(e) = sink.close().await {
                                tracing::debug!("closing panel socket: {e}");
                                return Ok(());
                            }
                        }
                    }
                },
                _ = ka.tick(), if close_deadline.is_none() => {
                    sink.send(checked_message("ping 1")?).await?;
                }
                _ = ws_ping.tick(), if close_deadline.is_none() => {
                    if pong_due.is_none() {
                        pong_due = Some(Instant::now() + WS_PING_TIMEOUT);
                        sink.send(Message::Ping(Default::default())).await?;
                    }
                }
                _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    if close_deadline.is_some() {
                        return Ok(());
                    }
                    return Err(PanelError::Timeout);
                }
            }
        }
    }

    fn handle_text(&self, msg: &str) {
        if let Some(rest) = msg.strip_prefix("paired ") {
            // "paired <role> ... <key>"
            let words: Vec<&str> = std::iter::once("paired").chain(rest.split_whitespace()).collect();
            let key = words
                .iter()
                .skip(2)
                .find(|w| is_valid_token(w))
                .map(|w| (*w).to_owned());
            let role = {
                let mut info = lock(&self.inner.info);
                if let Some(role) = words.get(1) {
                    info.role = (*role).to_owned();
                }
                info.role.clone()
            };
            self.emit(PanelEvent::Paired { role, key });
            return;
        }
        let kind = lock(&self.inner.info).apply(msg);
        if let Some(kind) = kind {
            self.emit(PanelEvent::Info(kind));
        }
    }

    /// Close the socket and wait (bounded) until `run` has returned, so everything queued before the close
    /// (e.g. a key press's final `control release`) has been written to the socket. No-op when not connected.
    pub async fn close(&self) {
        let notified = self.inner.finished.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let queued = match lock(&self.inner.outgoing).as_ref() {
            Some(tx) => tx.send(Outgoing::Close).is_ok(),
            None => false,
        };
        if queued {
            // the socket close itself is bounded by CLOSE_TIMEOUT inside `run`
            let _ = tokio::time::timeout(CLOSE_TIMEOUT + Duration::from_secs(1), notified).await;
        }
    }

    /// `pair?`: the radio shows a 6-digit pairing code on its screen.
    pub async fn request_pair_code(&self) -> Result<(), PanelError> {
        self.enqueue("pair?")
    }

    /// `pair <code> <name>`; the reply arrives as `PanelEvent::Paired`.
    pub async fn pair(&self, code: &str, name: &str) -> Result<(), PanelError> {
        self.enqueue(&format!("pair {code} {name}"))
    }

    /// Press and release a key: needs role operate/admin (else `ControlDenied`); sends `control take`, waits
    /// 0.2 s, `key K 1`, waits `hold`, then always `key K 0`, 0.1 s, `control release`.
    pub async fn press(&self, key: RadioKey, hold: Duration) -> Result<(), PanelError> {
        let role_ok = {
            let info = lock(&self.inner.info);
            info.role == "operate" || info.role == "admin"
        };
        if !role_ok {
            return Err(PanelError::ControlDenied(CONTROL_DENIED.to_owned()));
        }
        let name = key.as_str();
        self.enqueue("control take")?;
        let mut guard = KeyReleaseGuard {
            client: self,
            key,
            key_down_sent: false,
            key_up_sent: false,
            released: false,
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        let down = self.enqueue(&format!("key {name} 1"));
        guard.key_down_sent = true;
        if down.is_ok() {
            tokio::time::sleep(hold).await;
        }
        // finally: key up, then hand control back (the guard does the same if this future is dropped)
        let up = self.enqueue(&format!("key {name} 0"));
        guard.key_up_sent = true;
        tokio::time::sleep(Duration::from_millis(100)).await;
        guard.released = true;
        let release = self.enqueue("control release");
        down.and(up).and(release)
    }

    /// Test hook: try to send arbitrary text through the allowlist (returns `NotAllowed` for anything else).
    /// This is the same checked path every method uses; it can never bypass [`is_allowed`].
    pub async fn send_checked(&self, text: &str) -> Result<(), PanelError> {
        self.enqueue(text)
    }
}
