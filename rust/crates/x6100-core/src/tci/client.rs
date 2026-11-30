//! Async TCI client. One WebSocket carries text commands and binary audio/IQ frames. Port of `tci/client.py`.
//! Owner: B.
//!
//! Design (fixed for all porters):
//! * [`TciClient`] is a cheap `Clone` handle (`Arc` inside). One task calls [`TciClient::run`], which returns when
//!   the socket closes; any other task may call the `send`/`set_*` methods or [`TciClient::close`] concurrently.
//! * While not connected, every send is a silent no-op returning `Ok(())` (as in Python).
//! * Incoming text is parsed, applied to the shared [`RadioState`] *first*, then reported through the event
//!   handler. The handler runs on the client's task (keep it cheap: push into a channel).
//! * `STREAM_TX_CHRONO` frames are answered inside `run` from the [`TxSource`] (if any) with `STREAM_TX_AUDIO`
//!   of `max(1, length/2)` stereo frames at the header's sample rate (48000 if 0) and receiver.
//! * websocket: no max message size, 6 s open timeout, 20 s ping interval/timeout.

// `tci_args![..]` builds a Vec; passing `&tci_args![..]` as `&[Arg]` is intended.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};

use super::protocol::{format_command, parse_commands, Arg, Command};
use super::state::{RadioState, StateField};
use super::stream::{decode_stream, encode_tx_audio, StreamHeader, HEADER_SIZE, STREAM_RX_AUDIO, STREAM_TX_CHRONO};

/// Supplies TX audio while keyed with TCI audio (microphone, file player). Called from the network task.
pub trait TxSource: Send + Sync {
    /// Return `frames` stereo frames as interleaved f32 (`len == 2 * frames`), values in -1..1.
    fn read_frames(&self, frames: usize) -> Vec<f32>;
}

/// Everything the client reports. Text commands arrive after the state was updated.
#[derive(Debug, Clone)]
pub enum TciEvent {
    /// Every parsed text command; `changed` is what `RadioState::apply` returned.
    Command { cmd: Command, changed: Option<StateField> },
    /// RX audio frame, decoded to f32 interleaved stereo.
    Audio { header: StreamHeader, samples: Vec<f32> },
    /// IQ / other binary frames, raw (header included).
    Stream { header: StreamHeader, frame: Vec<u8> },
}

pub type TciEventHandler = Arc<dyn Fn(TciEvent) + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("websocket: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("timed out opening the connection")]
    Timeout,
    #[error("connection closed")]
    Closed,
}

/// websocket open timeout (Python `open_timeout=6`).
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(6);
/// websocket keepalive ping interval and pong timeout (Python `ping_interval=20, ping_timeout=20`).
pub const PING_INTERVAL: Duration = Duration::from_secs(20);
pub const PING_TIMEOUT: Duration = Duration::from_secs(20);
/// How long [`TciClient::close`] waits for the close handshake / `run` to finish.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// What other tasks hand to the task inside `run`.
enum Outgoing {
    Msg(Message),
    Close,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Inner {
    url: String,
    state: Mutex<RadioState>,
    handler: Mutex<Option<TciEventHandler>>,
    tx_source: Mutex<Option<Arc<dyn TxSource>>>,
    /// Some while connected; the `run` task drains it into the socket (keeps sends ordered).
    out: Mutex<Option<mpsc::UnboundedSender<Outgoing>>>,
    connected: AtomicBool,
    finished: Notify,
    rx_frames: AtomicU64,
    tx_frames: AtomicU64,
}

/// Connect once with [`TciClient::run`]; it returns when the socket closes.
#[derive(Clone)]
pub struct TciClient {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for TciClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TciClient").field("url", &self.inner.url).finish_non_exhaustive()
    }
}

/// Clears the connection fields when `run` returns, however it returns.
struct Connected<'a>(&'a Inner);

impl Drop for Connected<'_> {
    fn drop(&mut self) {
        self.0.connected.store(false, Ordering::SeqCst);
        *lock(&self.0.out) = None;
        self.0.finished.notify_waiters();
    }
}

impl TciClient {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(Inner {
                url: url.into(),
                state: Mutex::new(RadioState::default()),
                handler: Mutex::new(None),
                tx_source: Mutex::new(None),
                out: Mutex::new(None),
                connected: AtomicBool::new(false),
                finished: Notify::new(),
                rx_frames: AtomicU64::new(0),
                tx_frames: AtomicU64::new(0),
            }),
        }
    }

    pub fn url(&self) -> &str {
        &self.inner.url
    }

    // connection ---------------------------------------------------------------------------------------

    /// Connect and serve the socket until it closes (Ok) or fails (Err).
    pub async fn run(&self) -> Result<(), ClientError> {
        let config = WebSocketConfig::default().max_message_size(None).max_frame_size(None);
        let connect = tokio_tungstenite::connect_async_with_config(self.inner.url.as_str(), Some(config), true);
        let (ws, _response) = tokio::time::timeout(OPEN_TIMEOUT, connect).await.map_err(|_| ClientError::Timeout)??;
        let (mut sink, mut stream) = ws.split();

        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        *lock(&self.inner.out) = Some(out_tx);
        self.inner.connected.store(true, Ordering::SeqCst);
        let _guard = Connected(&self.inner);

        let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ping_sent: Option<Instant> = None;
        let mut closing = false;
        let close_deadline = tokio::time::sleep(Duration::from_secs(365 * 24 * 3600)); // armed by close
        tokio::pin!(close_deadline);

        loop {
            tokio::select! {
                msg = stream.next() => match msg {
                    None => return Ok(()),
                    Some(Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed)) => {
                        return Ok(())
                    }
                    Some(Err(e)) => return Err(e.into()),
                    Some(Ok(Message::Text(text))) => self.on_text(text.as_str()),
                    Some(Ok(Message::Binary(frame))) => {
                        if let Some(reply) = self.on_binary(&frame) {
                            sink.send(reply).await?;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => ping_sent = None,
                    Some(Ok(Message::Close(_))) => {
                        // tungstenite queues the close reply; flush it and finish like Python's iterator does
                        let _ = sink.flush().await;
                        return Ok(());
                    }
                    Some(Ok(_)) => {}
                },
                out = out_rx.recv(), if !closing => match out {
                    Some(Outgoing::Msg(m)) => sink.send(m).await?,
                    Some(Outgoing::Close) | None => {
                        closing = true;
                        close_deadline.as_mut().reset(tokio::time::Instant::now() + CLOSE_WAIT);
                        // sends the close frame; keep reading until the peer answers (or the wait times out)
                        if sink.close().await.is_err() {
                            return Ok(());
                        }
                    }
                },
                _ = &mut close_deadline, if closing => return Ok(()),
                _ = ping.tick() => {
                    if let Some(sent) = ping_sent {
                        if sent.elapsed() >= PING_TIMEOUT {
                            return Err(ClientError::WebSocket(tungstenite::Error::Io(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "keepalive ping timeout",
                            ))));
                        }
                    } else if !closing {
                        sink.send(Message::Ping(Default::default())).await?;
                        ping_sent = Some(Instant::now());
                    }
                }
            }
        }
    }

    /// Close the socket (makes `run` return). No-op when not connected. Waits (bounded) for `run` to finish
    /// the close handshake, like Python's `await ws.close()`. Anything sent before `close` is flushed first.
    pub async fn close(&self) {
        let notified = self.inner.finished.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let queued = match lock(&self.inner.out).as_ref() {
            Some(tx) => tx.send(Outgoing::Close).is_ok(),
            None => false,
        };
        if queued {
            let _ = tokio::time::timeout(CLOSE_WAIT, notified).await;
        }
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    // state / hooks ------------------------------------------------------------------------------------

    /// Snapshot of the radio state.
    pub fn state(&self) -> RadioState {
        lock(&self.inner.state).clone()
    }

    /// Read the state without cloning it.
    pub fn with_state<R>(&self, f: impl FnOnce(&RadioState) -> R) -> R {
        f(&lock(&self.inner.state))
    }

    pub fn set_event_handler(&self, handler: Option<TciEventHandler>) {
        *lock(&self.inner.handler) = handler;
    }

    pub fn set_tx_source(&self, source: Option<Arc<dyn TxSource>>) {
        *lock(&self.inner.tx_source) = source;
    }

    pub fn rx_frames(&self) -> u64 {
        self.inner.rx_frames.load(Ordering::Relaxed)
    }

    pub fn tx_frames(&self) -> u64 {
        self.inner.tx_frames.load(Ordering::Relaxed)
    }

    // sending ------------------------------------------------------------------------------------------

    pub async fn send(&self, name: &str, args: &[Arg]) -> Result<(), ClientError> {
        self.send_raw(&format_command(name, args)).await
    }

    pub async fn send_raw(&self, text: &str) -> Result<(), ClientError> {
        if let Some(tx) = lock(&self.inner.out).as_ref() {
            // a send racing a disconnect is dropped silently, as if it came just after
            let _ = tx.send(Outgoing::Msg(Message::text(text)));
        }
        Ok(())
    }

    // convenience commands (receiver 0) ----------------------------------------------------------------

    pub async fn set_freq(&self, hz: i64, channel: i64) -> Result<(), ClientError> {
        self.send("vfo", &crate::tci_args![0, channel, hz]).await
    }

    pub async fn set_mode(&self, mode: &str) -> Result<(), ClientError> {
        self.send("modulation", &crate::tci_args![0, mode]).await
    }

    pub async fn set_filter(&self, lo: i64, hi: i64) -> Result<(), ClientError> {
        self.send("rx_filter_band", &crate::tci_args![0, lo, hi]).await
    }

    pub async fn set_agc(&self, mode: &str) -> Result<(), ClientError> {
        self.send("agc_mode", &crate::tci_args![0, mode]).await
    }

    pub async fn set_rit(&self, enable: Option<bool>, offset: Option<i64>) -> Result<(), ClientError> {
        if let Some(enable) = enable {
            self.send("rit_enable", &crate::tci_args![0, enable]).await?;
        }
        if let Some(offset) = offset {
            self.send("rit_offset", &crate::tci_args![0, offset]).await?;
        }
        Ok(())
    }

    pub async fn set_split(&self, enable: bool) -> Result<(), ClientError> {
        self.send("split_enable", &crate::tci_args![0, enable]).await
    }

    pub async fn set_lock(&self, enable: bool) -> Result<(), ClientError> {
        self.send("lock", &crate::tci_args![0, enable]).await
    }

    pub async fn set_drive(&self, value: i64) -> Result<(), ClientError> {
        self.send("drive", &crate::tci_args![0, value]).await
    }

    /// `trx:0,true,tci;` when keying with TCI audio, else `trx:0,<on>;`.
    pub async fn set_ptt(&self, on: bool, use_tci_audio: bool) -> Result<(), ClientError> {
        if on && use_tci_audio {
            self.send("trx", &crate::tci_args![0, true, "tci"]).await
        } else {
            self.send("trx", &crate::tci_args![0, on]).await
        }
    }

    pub async fn start_audio(&self) -> Result<(), ClientError> {
        self.send("audio_start", &crate::tci_args![0]).await
    }

    pub async fn stop_audio(&self) -> Result<(), ClientError> {
        self.send("audio_stop", &crate::tci_args![0]).await
    }

    // receiving ----------------------------------------------------------------------------------------

    fn emit(&self, event: TciEvent) {
        let handler = lock(&self.inner.handler).clone();
        if let Some(handler) = handler {
            handler(event);
        }
    }

    fn on_text(&self, text: &str) {
        for cmd in parse_commands(text) {
            let changed = lock(&self.inner.state).apply(&cmd);
            self.emit(TciEvent::Command { cmd, changed });
        }
    }

    /// Handle one binary frame; returns the TX audio reply to a TX_CHRONO request, if any.
    fn on_binary(&self, frame: &[u8]) -> Option<Message> {
        if frame.len() < HEADER_SIZE {
            return None;
        }
        let header = StreamHeader::unpack(frame).ok()?;
        match header.stream_type {
            STREAM_RX_AUDIO => {
                self.inner.rx_frames.fetch_add(1, Ordering::Relaxed);
                if lock(&self.inner.handler).is_some() {
                    match decode_stream(frame) {
                        Ok((_, samples)) => self.emit(TciEvent::Audio { header, samples }),
                        Err(e) => tracing::debug!("dropping undecodable RX audio frame: {e}"),
                    }
                }
                None
            }
            STREAM_TX_CHRONO => {
                // the radio asks for `length` TX samples; answer with the same count
                let source = lock(&self.inner.tx_source).clone()?;
                let frames = (header.length as usize / 2).max(1);
                let data = source.read_frames(frames);
                self.inner.tx_frames.fetch_add(1, Ordering::Relaxed);
                let rate = if header.sample_rate == 0 { 48000 } else { header.sample_rate };
                Some(Message::binary(encode_tx_audio(&data, rate, header.receiver)))
            }
            _ => {
                self.emit(TciEvent::Stream { header, frame: frame.to_vec() });
                None
            }
        }
    }
}
