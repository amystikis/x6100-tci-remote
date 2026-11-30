//! The network worker: a dedicated OS thread running a tokio runtime that owns both radio sessions, bridged to
//! the iced app by channels. Port of `gui/worker.py`. Owner: D.
//!
//! ```text
//!  iced App (GUI thread)                         worker thread (tokio runtime)
//!  ─────────────────────                         ──────────────────────────────
//!  WorkerHandle::connect_to(..) ──WorkerCommand──▶ command loop ─▶ TCI session  (TciClient, reconnect 1,2,4..10 s)
//!                                 (unbounded mpsc)               ─▶ panel session (PanelClient, reconnect 1,2,4..10 s)
//!  Message::Worker(WorkerEvent) ◀──WorkerEvent──── both sessions
//!     (Subscription built from EventStream)  (unbounded mpsc)
//!  RX audio does NOT go through iced: the worker pushes it straight into an `RxAudioSink` (audio.rs feed).
//!  TX audio: the app hands an `Arc<dyn TxSource>` to the worker (SetTxSource), the TCI client pulls from it.
//! ```
//!
//! Rules (from CLAUDE.md, non-negotiable):
//! * Nothing in the GUI talks to a socket; every action is a [`WorkerCommand`].
//! * `Disconnect` and `Shutdown` send `trx:0,false` on the TCI socket **first**, then close.
//! * `Shutdown` first waits (max 4 s) for key presses in flight to finish with their key-up, then disconnects the
//!   panel and TCI sessions. [`WorkerHandle::shutdown`] blocks the caller up to 6 s.
//! * Panel key presses go only through `PanelClient::press(RadioKey, ..)` (allowlist enforced in core).

use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use futures_util::stream::{self, BoxStream, StreamExt};
use tokio::sync::mpsc;
use x6100_core::fakeradio::{self, FakeServer};
use x6100_core::panelinfo::{InfoKind, PanelInfo};
use x6100_core::spectrum::{PanelClient, PanelError, PanelEvent, RadioKey, SpectrumFrame};
use x6100_core::tci::{Arg, RadioState, StateField, TciClient, TciEvent, TxSource};

/// Max wait of [`WorkerHandle::shutdown`].
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);
/// Max wait for key presses in flight during shutdown.
pub const PRESS_DRAIN_TIMEOUT: Duration = Duration::from_secs(4);
/// Reconnect backoff cap.
pub const MAX_BACKOFF: Duration = Duration::from_secs(10);

/// Receives the radio's RX audio on the worker thread (f32 interleaved stereo). Keep it cheap and non-blocking.
pub trait RxAudioSink: Send + Sync {
    fn push(&self, samples: &[f32], sample_rate: u32);
}

/// Connection state of one session (Python: "connecting" | "connected" | "disconnected" + detail).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkStatus {
    /// url being tried
    Connecting(String),
    Connected,
    /// reason, e.g. "connection refused - retrying in 2s", or "" after a deliberate disconnect
    Disconnected(String),
}

/// GUI -> worker.
pub enum WorkerCommand {
    /// (Re)connect the TCI session (drops any previous one first, sending trx:0,false).
    Connect {
        url: String,
    },
    /// Send trx:0,false, close the TCI session, stop reconnecting; also disconnects the panel.
    Disconnect,
    /// (Re)connect the panel session with a fresh PanelInfo (never show another radio's spots).
    ConnectPanel {
        url: String,
    },
    DisconnectPanel,
    /// Pairing key used on the next panel connection ("" for none).
    SetPanelToken(String),
    PressKey {
        key: RadioKey,
        hold: Duration,
    },
    RequestPairCode,
    Pair {
        code: String,
        name: String,
    },
    /// Empty the CW decoder history held in the worker's PanelInfo (Python `clear_cw`).
    ClearCw,
    /// Raw TCI command, e.g. `Send { name: "vfo".into(), args: tci_args![0, 0, hz] }`.
    Send {
        name: String,
        args: Vec<Arg>,
    },
    SetPtt {
        on: bool,
        use_tci_audio: bool,
    },
    /// Remembered; re-sent (`audio_start:0;`) after every reconnect.
    SetAudio(bool),
    SetTxSource(Option<Arc<dyn TxSource>>),
    /// Start the built-in fake radio + panel on the worker runtime (port 0); answers `WorkerEvent::DemoReady`.
    StartDemo,
    /// Drain key presses, disconnect both sessions (trx:0,false first), then ack and stop the runtime.
    Shutdown {
        done: std::sync::mpsc::Sender<()>,
    },
}

impl std::fmt::Debug for WorkerCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkerCommand::Connect { url } => f.debug_struct("Connect").field("url", url).finish(),
            WorkerCommand::Disconnect => f.write_str("Disconnect"),
            WorkerCommand::ConnectPanel { url } => f.debug_struct("ConnectPanel").field("url", url).finish(),
            WorkerCommand::DisconnectPanel => f.write_str("DisconnectPanel"),
            // never log the pairing key itself
            WorkerCommand::SetPanelToken(t) => f
                .debug_tuple("SetPanelToken")
                .field(&if t.is_empty() { "<none>" } else { "<set>" })
                .finish(),
            WorkerCommand::PressKey { key, hold } => f
                .debug_struct("PressKey")
                .field("key", key)
                .field("hold", hold)
                .finish(),
            WorkerCommand::RequestPairCode => f.write_str("RequestPairCode"),
            WorkerCommand::Pair { name, .. } => f.debug_struct("Pair").field("name", name).finish_non_exhaustive(),
            WorkerCommand::ClearCw => f.write_str("ClearCw"),
            WorkerCommand::Send { name, args } => {
                f.debug_struct("Send").field("name", name).field("args", args).finish()
            }
            WorkerCommand::SetPtt { on, use_tci_audio } => f
                .debug_struct("SetPtt")
                .field("on", on)
                .field("use_tci_audio", use_tci_audio)
                .finish(),
            WorkerCommand::SetAudio(on) => f.debug_tuple("SetAudio").field(on).finish(),
            WorkerCommand::SetTxSource(s) => f.debug_tuple("SetTxSource").field(&s.is_some()).finish(),
            WorkerCommand::StartDemo => f.write_str("StartDemo"),
            WorkerCommand::Shutdown { .. } => f.write_str("Shutdown"),
        }
    }
}

/// Worker -> GUI. Clone + Debug so it can live inside the iced `Message`.
#[derive(Debug, Clone)]
pub enum WorkerEvent {
    /// TCI session status.
    Status(LinkStatus),
    /// A text command changed the state; `state` is a snapshot taken after applying it. A fresh `RadioState`
    /// starts with every new connection attempt.
    Changed {
        field: StateField,
        state: Arc<RadioState>,
    },
    /// Every text command except rx_smeter, for the protocol log.
    Raw(String),
    Spectrum(Arc<SpectrumFrame>),
    /// A panel line was applied; `info` is a snapshot of the worker's PanelInfo.
    PanelInfo {
        kind: InfoKind,
        info: Arc<PanelInfo>,
    },
    PanelStatus(LinkStatus),
    /// Something to tell the user (key refused, pairing failure, ...).
    PanelNotice(String),
    /// Reply to pairing; `key` is "" if the reply held no valid token.
    PanelPaired {
        role: String,
        key: String,
    },
    /// Fake radio is up (answer to StartDemo).
    DemoReady {
        tci_url: String,
        panel_url: String,
    },
    /// StartDemo failed.
    DemoFailed(String),
}

/// One-shot bridge from an mpsc receiver to an iced `Subscription`.
///
/// `Subscription::run_with` needs a `Hash` identity and a non-capturing `fn(&D) -> Stream`; this holds the
/// receiver behind `Arc<Mutex<Option<..>>>` and hashes only by `id`, so the subscription is created once and the
/// stream takes the receiver on first run (a later rebuild with the same id is not restarted by iced).
pub struct EventStream<T> {
    id: u64,
    rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<T>>>>,
}

impl<T> Clone for EventStream<T> {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            rx: Arc::clone(&self.rx),
        }
    }
}

impl<T> Hash for EventStream<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl<T: Send + 'static> EventStream<T> {
    pub fn new(rx: mpsc::UnboundedReceiver<T>) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            rx: Arc::new(Mutex::new(Some(rx))),
        }
    }

    /// The iced subscription yielding every received item (`.map(Message::Worker)` in the app).
    pub fn subscription(&self) -> iced::Subscription<T> {
        iced::Subscription::run_with(self.clone(), Self::stream)
    }

    /// Take the receiver out (tests, or a consumer that is not iced); the subscription then yields nothing.
    #[cfg(test)]
    pub fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<T>> {
        self.rx.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn stream(&self) -> BoxStream<'static, T> {
        let rx = self.rx.lock().unwrap_or_else(|e| e.into_inner()).take();
        match rx {
            Some(rx) => stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) }).boxed(),
            None => stream::empty().boxed(),
        }
    }
}

/// The GUI's handle on the worker thread. Methods never block (except `shutdown`).
pub struct WorkerHandle {
    cmd: mpsc::UnboundedSender<WorkerCommand>,
    runtime: tokio::runtime::Handle,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for WorkerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerHandle").finish_non_exhaustive()
    }
}

impl WorkerHandle {
    /// Start the worker thread + runtime. RX audio goes to `rx_audio`; events come out of the returned stream.
    pub fn spawn(rx_audio: Arc<dyn RxAudioSink>) -> std::io::Result<(WorkerHandle, EventStream<WorkerEvent>)> {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (rt_tx, rt_rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new().name("tci-loop".into()).spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("tci-worker")
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = rt_tx.send(Err(e));
                    return;
                }
            };
            let _ = rt_tx.send(Ok(runtime.handle().clone()));
            runtime.block_on(Worker::new(ev_tx, rx_audio).run(cmd_rx));
            // tasks still alive (fake radio servers, an IPC server) are dropped with the runtime
            runtime.shutdown_timeout(Duration::from_secs(1));
        })?;
        let runtime = match rt_rx.recv() {
            Ok(Ok(handle)) => handle,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(std::io::Error::other("the worker thread did not start")),
        };
        let handle = WorkerHandle {
            cmd: cmd_tx,
            runtime,
            thread: Some(thread),
        };
        Ok((handle, EventStream::new(ev_rx)))
    }

    /// The worker's tokio runtime (used to host the IPC server).
    pub fn runtime(&self) -> tokio::runtime::Handle {
        self.runtime.clone()
    }

    /// Queue a command (silently dropped once the worker is gone).
    pub fn submit(&self, command: WorkerCommand) {
        let _ = self.cmd.send(command);
    }

    pub fn connect_to(&self, url: &str) {
        self.submit(WorkerCommand::Connect { url: url.to_owned() });
    }

    pub fn disconnect_from(&self) {
        self.submit(WorkerCommand::Disconnect);
    }

    pub fn connect_panel(&self, url: &str) {
        self.submit(WorkerCommand::ConnectPanel { url: url.to_owned() });
    }

    pub fn disconnect_panel(&self) {
        self.submit(WorkerCommand::DisconnectPanel);
    }

    pub fn set_panel_token(&self, token: &str) {
        self.submit(WorkerCommand::SetPanelToken(token.to_owned()));
    }

    pub fn press_key(&self, key: RadioKey) {
        self.submit(WorkerCommand::PressKey {
            key,
            hold: x6100_core::spectrum::DEFAULT_HOLD,
        });
    }

    pub fn request_pair_code(&self) {
        self.submit(WorkerCommand::RequestPairCode);
    }

    pub fn pair_panel(&self, code: &str, name: &str) {
        self.submit(WorkerCommand::Pair {
            code: code.to_owned(),
            name: name.to_owned(),
        });
    }

    pub fn clear_cw(&self) {
        self.submit(WorkerCommand::ClearCw);
    }

    pub fn send(&self, name: &str, args: Vec<Arg>) {
        self.submit(WorkerCommand::Send {
            name: name.to_owned(),
            args,
        });
    }

    pub fn set_ptt(&self, on: bool, use_tci_audio: bool) {
        self.submit(WorkerCommand::SetPtt { on, use_tci_audio });
    }

    pub fn set_audio(&self, on: bool) {
        self.submit(WorkerCommand::SetAudio(on));
    }

    pub fn set_tx_source(&self, source: Option<Arc<dyn TxSource>>) {
        self.submit(WorkerCommand::SetTxSource(source));
    }

    pub fn start_demo(&self) {
        self.submit(WorkerCommand::StartDemo);
    }

    /// Unkey + disconnect everything and stop the thread; blocks up to [`SHUTDOWN_TIMEOUT`]. Idempotent.
    pub fn shutdown(&mut self) {
        let Some(thread) = self.thread.take() else { return };
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        if self.cmd.send(WorkerCommand::Shutdown { done: done_tx }).is_err() {
            let _ = thread.join(); // the loop is already gone
            return;
        }
        match done_rx.recv_timeout(SHUTDOWN_TIMEOUT) {
            // the runtime stops right after the ack (≤1 s for leftover tasks)
            Ok(()) => {
                let _ = thread.join();
            }
            Err(_) => tracing::warn!(
                "worker did not shut down within {:?}; leaving it behind",
                SHUTDOWN_TIMEOUT
            ),
        }
    }
}

impl Drop for WorkerHandle {
    /// Calls `shutdown` (never leave the radio keyed, even on an unexpected exit).
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ------------------------------------------------------------------------------------------------------------------
// worker internals (run on the worker thread's runtime)
// ------------------------------------------------------------------------------------------------------------------

type Events = mpsc::UnboundedSender<WorkerEvent>;

fn emit(events: &Events, event: WorkerEvent) {
    let _ = events.send(event); // the app is gone: nothing to tell
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Next reconnect delay: 1, 2, 4, 8, 10, 10, ... seconds.
fn next_backoff(backoff: u64) -> u64 {
    (backoff * 2).min(MAX_BACKOFF.as_secs())
}

/// State shared between the command loop and the session tasks.
struct Shared {
    events: Events,
    rx_audio: Arc<dyn RxAudioSink>,
    /// The TCI client of the current connection attempt (None between attempts).
    client: Mutex<Option<TciClient>>,
    tx_source: Mutex<Option<Arc<dyn TxSource>>>,
    audio_on: AtomicBool,
    /// The panel client of the current connection attempt.
    panel_client: Mutex<Option<PanelClient>>,
    /// Decoded panel text; replaced on every ConnectPanel (never show another radio's spots), kept across
    /// reconnects of the same radio.
    info: Mutex<Arc<Mutex<PanelInfo>>>,
    /// Key presses in flight (each must finish with its key-up before shutdown).
    pressing: AtomicUsize,
    /// The pairing key, read afresh for every panel connection attempt (a pairing made while connected must
    /// authenticate the reconnects too, as Python's `_panel_session` re-reads `_panel_token`).
    panel_token: Mutex<String>,
    /// Bumped by every (dis)connect: a session whose generation is stale stops instead of reconnecting
    /// (Python `_want` / `_panel_want`).
    tci_gen: AtomicU64,
    panel_gen: AtomicU64,
}

impl Shared {
    fn emit(&self, event: WorkerEvent) {
        emit(&self.events, event);
    }

    fn notice(&self, text: impl Into<String>) {
        self.emit(WorkerEvent::PanelNotice(text.into()));
    }

    fn client(&self) -> Option<TciClient> {
        lock(&self.client).clone()
    }

    fn panel_client(&self) -> Option<PanelClient> {
        lock(&self.panel_client).clone()
    }
}

struct Worker {
    shared: Arc<Shared>,
    tci_task: Option<tokio::task::JoinHandle<()>>,
    panel_task: Option<tokio::task::JoinHandle<()>>,
    /// Fake radio + panel servers of `--demo`, alive until the runtime stops.
    demo: Vec<FakeServer>,
}

impl Worker {
    fn new(events: Events, rx_audio: Arc<dyn RxAudioSink>) -> Self {
        Self {
            shared: Arc::new(Shared {
                events,
                rx_audio,
                client: Mutex::new(None),
                tx_source: Mutex::new(None),
                audio_on: AtomicBool::new(false),
                panel_client: Mutex::new(None),
                info: Mutex::new(Arc::new(Mutex::new(PanelInfo::default()))),
                pressing: AtomicUsize::new(0),
                panel_token: Mutex::new(String::new()),
                tci_gen: AtomicU64::new(0),
                panel_gen: AtomicU64::new(0),
            }),
            tci_task: None,
            panel_task: None,
            demo: Vec::new(),
        }
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<WorkerCommand>) {
        while let Some(command) = commands.recv().await {
            tracing::debug!(?command, "worker command");
            match command {
                WorkerCommand::Shutdown { done } => {
                    self.shutdown().await;
                    let _ = done.send(());
                    return;
                }
                other => self.handle(other).await,
            }
        }
        // every handle is gone without a Shutdown: still never leave the radio keyed
        self.shutdown().await;
    }

    async fn handle(&mut self, command: WorkerCommand) {
        let shared = &self.shared;
        match command {
            WorkerCommand::Connect { url } => self.connect(url).await,
            WorkerCommand::Disconnect => {
                self.disconnect().await;
                self.disconnect_panel().await;
            }
            WorkerCommand::ConnectPanel { url } => self.connect_panel(url).await,
            WorkerCommand::DisconnectPanel => self.disconnect_panel().await,
            WorkerCommand::SetPanelToken(token) => *lock(&shared.panel_token) = token,
            WorkerCommand::PressKey { key, hold } => {
                let shared = Arc::clone(shared);
                tokio::spawn(async move { press(shared, key, hold).await });
            }
            WorkerCommand::RequestPairCode => {
                let shared = Arc::clone(shared);
                tokio::spawn(async move {
                    let Some(c) = shared.panel_client() else {
                        shared.notice("The panel connection is not up yet.");
                        return;
                    };
                    if let Err(e) = c.request_pair_code().await {
                        shared.notice(format!("Could not ask the radio for a pairing code: {e}"));
                    }
                });
            }
            WorkerCommand::Pair { code, name } => {
                let shared = Arc::clone(shared);
                tokio::spawn(async move {
                    let Some(c) = shared.panel_client() else {
                        shared.notice("The panel connection is not up yet.");
                        return;
                    };
                    if let Err(e) = c.pair(&code, &name).await {
                        shared.notice(format!("Pairing failed: {e}"));
                    }
                });
            }
            WorkerCommand::ClearCw => {
                let info = Arc::clone(&lock(&shared.info));
                lock(&info).cw_text.clear();
            }
            WorkerCommand::Send { name, args } => {
                if let Some(c) = shared.client() {
                    if let Err(e) = c.send(&name, &args).await {
                        tracing::debug!("send {name} failed: {e}");
                    }
                }
            }
            WorkerCommand::SetPtt { on, use_tci_audio } => {
                if let Some(c) = shared.client() {
                    if let Err(e) = c.set_ptt(on, use_tci_audio).await {
                        tracing::warn!("set_ptt({on}) failed: {e}");
                    }
                }
            }
            WorkerCommand::SetAudio(on) => {
                shared.audio_on.store(on, Ordering::SeqCst);
                if let Some(c) = shared.client() {
                    let name = if on { "audio_start" } else { "audio_stop" };
                    let _ = c.send(name, &[Arg::from(0)]).await;
                }
            }
            WorkerCommand::SetTxSource(source) => {
                *lock(&shared.tx_source) = source.clone();
                if let Some(c) = shared.client() {
                    c.set_tx_source(source);
                }
            }
            WorkerCommand::StartDemo => match start_demo().await {
                Ok((tci, panel)) => {
                    let event = WorkerEvent::DemoReady {
                        tci_url: local_url(&tci),
                        panel_url: local_url(&panel),
                    };
                    self.demo.push(tci);
                    self.demo.push(panel);
                    shared.emit(event);
                }
                Err(e) => shared.emit(WorkerEvent::DemoFailed(e.to_string())),
            },
            WorkerCommand::Shutdown { .. } => unreachable!("handled in run"),
        }
    }

    // TCI ---------------------------------------------------------------------------------------------------------

    async fn connect(&mut self, url: String) {
        self.disconnect().await;
        let shared = Arc::clone(&self.shared);
        let generation = shared.tci_gen.load(Ordering::SeqCst);
        self.tci_task = Some(tokio::spawn(tci_session(shared, url, generation)));
    }

    /// trx:0,false first (never leave the radio keyed), then close and stop reconnecting.
    async fn disconnect(&mut self) {
        self.shared.tci_gen.fetch_add(1, Ordering::SeqCst); // no reconnect from here on
        let client = lock(&self.shared.client).take();
        if let Some(c) = client {
            // unkey on the still-open socket, before anything tears it down
            if let Err(e) = c.send("trx", &[Arg::from(0), Arg::from(false)]).await {
                tracing::warn!("could not send trx:0,false before disconnecting: {e}");
            }
            c.close().await;
            c.set_event_handler(None);
        }
        if let Some(task) = self.tci_task.take() {
            task.abort();
        }
        self.shared
            .emit(WorkerEvent::Status(LinkStatus::Disconnected(String::new())));
    }

    // panel -------------------------------------------------------------------------------------------------------

    async fn connect_panel(&mut self, url: String) {
        self.disconnect_panel().await;
        let info = Arc::new(Mutex::new(PanelInfo::default())); // never show another radio's spots or bands
        *lock(&self.shared.info) = Arc::clone(&info);
        let shared = Arc::clone(&self.shared);
        let generation = shared.panel_gen.load(Ordering::SeqCst);
        self.panel_task = Some(tokio::spawn(panel_session(shared, url, info, generation)));
    }

    async fn disconnect_panel(&mut self) {
        self.shared.panel_gen.fetch_add(1, Ordering::SeqCst);
        let client = lock(&self.shared.panel_client).take();
        if let Some(c) = client {
            c.close().await;
            c.set_event_handler(None);
        }
        if let Some(task) = self.panel_task.take() {
            task.abort();
        }
        self.shared
            .emit(WorkerEvent::PanelStatus(LinkStatus::Disconnected(String::new())));
    }

    // shutdown ----------------------------------------------------------------------------------------------------

    async fn shutdown(&mut self) {
        // let key presses finish with their key-up (max 4 s)
        let deadline = tokio::time::Instant::now() + PRESS_DRAIN_TIMEOUT;
        while self.shared.pressing.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.disconnect_panel().await;
        self.disconnect().await;
        self.demo.clear();
    }
}

fn local_url(server: &FakeServer) -> String {
    format!("ws://127.0.0.1:{}/", server.port())
}

async fn start_demo() -> std::io::Result<(FakeServer, FakeServer)> {
    let (radio, tci) = fakeradio::serve_fake(0, false, fakeradio::DEFAULT_HOST).await?;
    let (_panel, panel) = fakeradio::serve_fake_panel(radio, 0, fakeradio::DEFAULT_HOST).await?;
    Ok((tci, panel))
}

async fn press(shared: Arc<Shared>, key: RadioKey, hold: Duration) {
    let Some(c) = shared.panel_client() else {
        shared.notice("The panel connection is not up yet.");
        return;
    };
    shared.pressing.fetch_add(1, Ordering::SeqCst);
    let result = c.press(key, hold).await;
    shared.pressing.fetch_sub(1, Ordering::SeqCst);
    match result {
        Ok(()) => {}
        Err(PanelError::ControlDenied(msg)) => shared.notice(msg),
        Err(e) => shared.notice(format!("Key {} failed: {e}", key.as_str())),
    }
}

/// One TCI connection after another until aborted (Python `_session`).
async fn tci_session(shared: Arc<Shared>, url: String, generation: u64) {
    let wanted = || shared.tci_gen.load(Ordering::SeqCst) == generation;
    let mut backoff = 1;
    while wanted() {
        shared.emit(WorkerEvent::Status(LinkStatus::Connecting(url.clone())));
        let client = TciClient::new(url.clone());
        client.set_tx_source(lock(&shared.tx_source).clone());
        client.set_event_handler(Some(tci_handler(&shared, &client)));
        *lock(&shared.client) = Some(client.clone());
        let reason = match client.run().await {
            Ok(()) => "connection closed".to_owned(),
            Err(e) => e.to_string(),
        };
        // the handler holds a clone of the client: break the cycle
        client.set_event_handler(None);
        if !wanted() {
            break; // a deliberate disconnect: that path clears the client and reports the status
        }
        *lock(&shared.client) = None;
        shared.emit(WorkerEvent::Status(LinkStatus::Disconnected(format!(
            "{reason} - retrying in {backoff}s"
        ))));
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = next_backoff(backoff);
    }
}

fn tci_handler(shared: &Arc<Shared>, client: &TciClient) -> x6100_core::tci::TciEventHandler {
    let shared = Arc::clone(shared);
    let client = client.clone();
    let announced = AtomicBool::new(false);
    Arc::new(move |event: TciEvent| match event {
        TciEvent::Command { cmd, changed } => {
            if !announced.swap(true, Ordering::SeqCst) {
                shared.emit(WorkerEvent::Status(LinkStatus::Connected));
                if shared.audio_on.load(Ordering::SeqCst) {
                    let c = client.clone();
                    tokio::spawn(async move {
                        let _ = c.send("audio_start", &[Arg::from(0)]).await;
                    });
                }
            }
            if cmd.name != "rx_smeter" {
                shared.emit(WorkerEvent::Raw(cmd.to_string()));
            }
            if let Some(field) = changed {
                shared.emit(WorkerEvent::Changed {
                    field,
                    state: Arc::new(client.state()),
                });
            }
        }
        TciEvent::Audio { header, samples } => shared.rx_audio.push(&samples, header.sample_rate),
        TciEvent::Stream { .. } => {}
    })
}

/// One panel connection after another until aborted (Python `_panel_session`).
async fn panel_session(shared: Arc<Shared>, url: String, info: Arc<Mutex<PanelInfo>>, generation: u64) {
    let wanted = || shared.panel_gen.load(Ordering::SeqCst) == generation;
    let mut backoff = 1;
    while wanted() {
        shared.emit(WorkerEvent::PanelStatus(LinkStatus::Connecting(url.clone())));
        let token = lock(&shared.panel_token).clone();
        let client = PanelClient::new(
            url.clone(),
            Some(Arc::clone(&info)),
            Some(token.as_str()).filter(|t| !t.is_empty()),
        );
        client.set_event_handler(Some(panel_handler(&shared, &info)));
        *lock(&shared.panel_client) = Some(client.clone());
        let reason = match client.run().await {
            Ok(()) => "connection closed".to_owned(),
            Err(e) => e.to_string(),
        };
        client.set_event_handler(None);
        if !wanted() {
            break;
        }
        *lock(&shared.panel_client) = None;
        shared.emit(WorkerEvent::PanelStatus(LinkStatus::Disconnected(format!(
            "{reason} - retrying in {backoff}s"
        ))));
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = next_backoff(backoff);
    }
}

fn panel_handler(shared: &Arc<Shared>, info: &Arc<Mutex<PanelInfo>>) -> x6100_core::spectrum::PanelEventHandler {
    let shared = Arc::clone(shared);
    let info = Arc::clone(info);
    Arc::new(move |event: PanelEvent| match event {
        PanelEvent::Open => shared.emit(WorkerEvent::PanelStatus(LinkStatus::Connected)),
        PanelEvent::Frame(frame) => shared.emit(WorkerEvent::Spectrum(frame)),
        PanelEvent::Info(kind) => {
            let snapshot = Arc::new(lock(&info).clone());
            shared.emit(WorkerEvent::PanelInfo { kind, info: snapshot });
        }
        PanelEvent::Paired { role, key } => shared.emit(WorkerEvent::PanelPaired {
            role,
            key: key.unwrap_or_default(),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps_at_ten_seconds() {
        let mut b = 1;
        let mut seen = vec![b];
        for _ in 0..6 {
            b = next_backoff(b);
            seen.push(b);
        }
        assert_eq!(seen, [1, 2, 4, 8, 10, 10, 10]);
    }

    struct NullSink(std::sync::atomic::AtomicU64);
    impl RxAudioSink for NullSink {
        fn push(&self, samples: &[f32], _rate: u32) {
            self.0.fetch_add(samples.len() as u64, Ordering::Relaxed);
        }
    }

    /// Wait (max 5 s) for an event matching `pred`.
    fn wait_for(rx: &mut mpsc::UnboundedReceiver<WorkerEvent>, pred: impl Fn(&WorkerEvent) -> bool) -> WorkerEvent {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok(ev) if pred(&ev) => return ev,
                Ok(_) => {}
                Err(_) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "timed out waiting for a worker event"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    fn wait_until(what: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !what() {
            assert!(std::time::Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn sessions_against_the_fake_radio_and_unkey_on_disconnect_and_shutdown() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (radio, server) = rt.block_on(fakeradio::serve_fake(0, false, "127.0.0.1")).unwrap();
        let (_panel, pserver) = rt
            .block_on(fakeradio::serve_fake_panel(radio.clone(), 0, "127.0.0.1"))
            .unwrap();
        let sink = Arc::new(NullSink(AtomicU64::new(0)));
        let (mut worker, events) = WorkerHandle::spawn(sink.clone()).unwrap();
        let mut rx = events.take_receiver().unwrap();
        let url = format!("ws://127.0.0.1:{}/", server.port());

        worker.connect_to(&url);
        wait_for(
            &mut rx,
            |e| matches!(e, WorkerEvent::Status(LinkStatus::Connecting(u)) if *u == url),
        );
        wait_for(&mut rx, |e| matches!(e, WorkerEvent::Status(LinkStatus::Connected)));
        wait_for(&mut rx, |e| matches!(e, WorkerEvent::Changed { .. }));

        worker.connect_panel(&format!("ws://127.0.0.1:{}/", pserver.port()));
        wait_for(&mut rx, |e| {
            matches!(e, WorkerEvent::PanelStatus(LinkStatus::Connected))
        });
        wait_for(&mut rx, |e| matches!(e, WorkerEvent::Spectrum(_)));

        worker.set_audio(true);
        wait_until(|| sink.0.load(Ordering::Relaxed) > 0);

        // keyed, then a deliberate disconnect: trx:0,false goes out first
        worker.set_ptt(true, false);
        wait_until(|| radio.snapshot().trx);
        worker.disconnect_from();
        wait_for(
            &mut rx,
            |e| matches!(e, WorkerEvent::Status(LinkStatus::Disconnected(d)) if d.is_empty()),
        );
        wait_until(|| !radio.snapshot().trx);
        assert!(radio.snapshot().log.iter().any(|l| l.starts_with("trx:0,false")));

        // reconnect, key, and shut down: unkeyed again
        worker.connect_to(&url);
        wait_for(&mut rx, |e| matches!(e, WorkerEvent::Status(LinkStatus::Connected)));
        worker.set_ptt(true, false);
        wait_until(|| radio.snapshot().trx);
        worker.shutdown();
        wait_until(|| !radio.snapshot().trx);
        worker.shutdown(); // idempotent
    }

    #[test]
    fn a_pairing_key_set_while_connected_authenticates_the_reconnect() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let radio = fakeradio::FakeRadio::new(false);
        let (panel, pserver) = rt
            .block_on(fakeradio::serve_fake_panel(radio.clone(), 0, "127.0.0.1"))
            .unwrap();
        let port = pserver.port();
        let (worker, events) = WorkerHandle::spawn(Arc::new(NullSink(AtomicU64::new(0)))).unwrap();
        let mut rx = events.take_receiver().unwrap();
        worker.connect_panel(&format!("ws://127.0.0.1:{port}/")); // no key yet
        wait_for(&mut rx, |e| matches!(e, WorkerEvent::PanelStatus(LinkStatus::Connected)));
        assert!(!panel.snapshot().log.iter().any(|l| l.starts_with("auth ")));

        // paired now (on_paired stores the key), then the link drops and comes back
        worker.set_panel_token(fakeradio::FakePanel::TOKEN);
        drop(pserver);
        wait_for(
            &mut rx,
            |e| matches!(e, WorkerEvent::PanelStatus(LinkStatus::Disconnected(d)) if !d.is_empty()),
        );
        let (panel2, _pserver2) = rt
            .block_on(fakeradio::serve_fake_panel(radio, port, "127.0.0.1"))
            .unwrap();
        wait_for(&mut rx, |e| matches!(e, WorkerEvent::PanelStatus(LinkStatus::Connected)));
        wait_until(|| !panel2.snapshot().log.is_empty());
        assert_eq!(
            panel2.snapshot().log[0],
            format!("auth {}", fakeradio::FakePanel::TOKEN)
        );
        drop(worker);
    }

    #[test]
    fn reconnects_with_backoff_and_demo_starts() {
        let (worker, events) = WorkerHandle::spawn(Arc::new(NullSink(AtomicU64::new(0)))).unwrap();
        let mut rx = events.take_receiver().unwrap();
        worker.connect_to("ws://127.0.0.1:9/"); // nothing listens there
        let ev = wait_for(
            &mut rx,
            |e| matches!(e, WorkerEvent::Status(LinkStatus::Disconnected(d)) if !d.is_empty()),
        );
        let WorkerEvent::Status(LinkStatus::Disconnected(detail)) = ev else {
            unreachable!()
        };
        assert!(detail.ends_with(" - retrying in 1s"), "{detail}");
        worker.press_key(RadioKey::Atu);
        let ev = wait_for(&mut rx, |e| matches!(e, WorkerEvent::PanelNotice(_)));
        assert!(matches!(ev, WorkerEvent::PanelNotice(m) if m == "The panel connection is not up yet."));

        worker.start_demo();
        let ev = wait_for(&mut rx, |e| {
            matches!(e, WorkerEvent::DemoReady { .. } | WorkerEvent::DemoFailed(_))
        });
        let WorkerEvent::DemoReady { tci_url, panel_url } = ev else {
            panic!("{ev:?}")
        };
        worker.connect_to(&tci_url);
        wait_for(&mut rx, |e| matches!(e, WorkerEvent::Status(LinkStatus::Connected)));
        worker.connect_panel(&panel_url);
        wait_for(&mut rx, |e| {
            matches!(e, WorkerEvent::PanelStatus(LinkStatus::Connected))
        });
        drop(worker); // Drop shuts down
    }
}
