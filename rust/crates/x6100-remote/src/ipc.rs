//! Tiny local control channel so an OS-level hotkey can drive the running app (`x6100-tci-remote --ptt toggle`).
//! Port of `ipc.py`. Owner: D.
//!
//! A per-user local socket (Unix domain socket on Linux/macOS, named pipe on Windows, via `interprocess`), never
//! reachable from the network. One line in (`ptt on|off|toggle` or `ping`), one line out. Only [`COMMANDS`]
//! exist; anything else gets `error: unknown command` without reaching the app. `ping` is answered by the server
//! itself (`pong`). The app applies exactly the same guards as its own PTT button (see `App::remote_command`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use crate::worker::EventStream;

pub const COMMANDS: [&str; 4] = ["ptt on", "ptt off", "ptt toggle", "ping"];
/// Environment override of the channel name (tests, two profiles).
pub const NAME_ENV: &str = "X6100_TCI_REMOTE_IPC";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(2500);

/// The commands that reach the app (ping never does).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PttAction {
    On,
    Off,
    Toggle,
}

impl PttAction {
    /// "ptt on" -> On, ...; None for anything else (including "ping").
    pub fn parse(cmd: &str) -> Option<Self> {
        match cmd {
            "ptt on" => Some(Self::On),
            "ptt off" => Some(Self::Off),
            "ptt toggle" => Some(Self::Toggle),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "ptt on",
            Self::Off => "ptt off",
            Self::Toggle => "ptt toggle",
        }
    }
}

/// `$X6100_TCI_REMOTE_IPC`, else `x6100-tci-remote-<user>`.
pub fn default_name() -> String {
    if let Some(name) = std::env::var_os(NAME_ENV).filter(|v| !v.is_empty()) {
        return name.to_string_lossy().into_owned();
    }
    // like Python's getpass.getuser()
    let user = ["LOGNAME", "USER", "LNAME", "USERNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "user".to_owned());
    format!("x6100-tci-remote-{user}")
}

/// Longest command line the server reads (anything longer is not a command).
const MAX_LINE: u64 = 64;
/// How long the server waits for a client's line, and for the app's answer.
const SERVER_READ_TIMEOUT: Duration = Duration::from_secs(5);
const APP_ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the socket lives. On Unix a socket *file* inside a directory only this user can enter
/// (`$XDG_RUNTIME_DIR`, else `<tmp>/x6100-tci-remote-<user>` created with mode 0700); never an abstract-namespace
/// socket, which every local user could reach. A `name` containing '/' is used as the path itself.
#[cfg(unix)]
fn socket_name(name: &str) -> std::io::Result<interprocess::local_socket::Name<'static>> {
    use interprocess::local_socket::{GenericFilePath, ToFsName};
    let path = if name.contains('/') {
        std::path::PathBuf::from(name)
    } else {
        private_dir()?.join(format!("{name}.sock"))
    };
    path.to_fs_name::<GenericFilePath>()
}

#[cfg(unix)]
fn private_dir() -> std::io::Result<std::path::PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from) {
        if dir.is_absolute() && dir.is_dir() {
            return Ok(dir); // per-user, mode 0700 by spec
        }
    }
    let user = default_name_user();
    let dir = std::env::temp_dir().join(format!("x6100-tci-remote-{user}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() {
        return Err(std::io::Error::other(format!("{} is not a directory", dir.display())));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        // only the owner may chmod: this fails if somebody else planted the directory
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

#[cfg(unix)]
fn default_name_user() -> String {
    ["LOGNAME", "USER", "LNAME", "USERNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty() && !v.contains('/')))
        .unwrap_or_else(|| "user".to_owned())
}

/// Windows: a named pipe (local only; remote pipe clients are rejected by interprocess' defaults).
#[cfg(not(unix))]
fn socket_name(name: &str) -> std::io::Result<interprocess::local_socket::Name<'static>> {
    use interprocess::local_socket::{GenericNamespaced, ToNsName};
    name.to_owned().to_ns_name::<GenericNamespaced>()
}

async fn client_exchange(cmd: &str, name: &str, timeout: Duration) -> (bool, String) {
    use interprocess::local_socket::tokio::{prelude::*, Stream};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let not_running = || {
        (
            false,
            "x6100-tci-remote is not running (or its window has not started yet)".to_owned(),
        )
    };
    let Ok(sock_name) = socket_name(name) else {
        return not_running();
    };
    let stream = match tokio::time::timeout(timeout, Stream::connect(sock_name)).await {
        Ok(Ok(stream)) => stream,
        _ => return not_running(),
    };
    let exchange = async {
        let mut send = &stream;
        send.write_all(format!("{cmd}\n").as_bytes()).await?;
        send.flush().await?;
        let mut line = String::new();
        BufReader::new((&stream).take(4096)).read_line(&mut line).await?;
        Ok::<_, std::io::Error>(line)
    };
    match tokio::time::timeout(timeout, exchange).await {
        Ok(Ok(line)) if !line.is_empty() => (true, line.trim().to_owned()),
        _ => (false, "no answer from x6100-tci-remote".to_owned()),
    }
}

/// Send one command to the running app (blocking; used by `--ptt` before any GUI exists).
/// Returns (reached_the_app, reply_text) with the Python messages ("x6100-tci-remote is not running (or its
/// window has not started yet)", "no answer from x6100-tci-remote", "unknown command '...'").
pub fn send_command(cmd: &str, name: Option<&str>, timeout: Duration) -> (bool, String) {
    if !COMMANDS.contains(&cmd) {
        return (false, format!("unknown command '{cmd}'"));
    }
    let name = name.map_or_else(default_name, str::to_owned);
    // own thread + runtime, so this also works when called from inside another runtime
    std::thread::scope(|scope| {
        scope
            .spawn(
                || match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt.block_on(client_exchange(cmd, &name, timeout)),
                    Err(e) => (false, format!("error: {e}")),
                },
            )
            .join()
            .unwrap_or_else(|_| (false, "error: IPC client failed".to_owned()))
    })
}

/// A PTT request from the IPC server; the app must call [`IpcRequest::reply`] exactly once (dropping it replies
/// "error: no answer"). `Clone` only so it can sit in the iced `Message`.
#[derive(Clone)]
pub struct IpcRequest {
    pub action: PttAction,
    reply: Arc<Mutex<Option<oneshot::Sender<String>>>>,
}

impl std::fmt::Debug for IpcRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcRequest")
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

impl IpcRequest {
    pub fn new(action: PttAction, reply: oneshot::Sender<String>) -> Self {
        Self {
            action,
            reply: Arc::new(Mutex::new(Some(reply))),
        }
    }

    pub fn reply(&self, text: impl Into<String>) {
        let sender = self.reply.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(sender) = sender {
            let _ = sender.send(text.into());
        }
    }
}

#[derive(Debug)]
pub enum IpcError {
    /// Another instance already answers on this name.
    AlreadyRunning,
    Io(std::io::Error),
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IpcError::AlreadyRunning => f.write_str("another x6100-tci-remote is already running"),
            IpcError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for IpcError {}

impl From<std::io::Error> for IpcError {
    fn from(e: std::io::Error) -> Self {
        IpcError::Io(e)
    }
}

/// The listening server; stops when dropped.
pub struct CommandServer {
    name: String,
    task: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for CommandServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandServer")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl CommandServer {
    /// Ping first (AlreadyRunning if answered), remove a stale socket, listen (this user only) on `runtime`.
    /// Requests come out of the returned stream (`.subscription().map(Message::Ipc)`).
    pub fn start(
        name: Option<&str>,
        runtime: &tokio::runtime::Handle,
    ) -> Result<(CommandServer, EventStream<IpcRequest>), IpcError> {
        use interprocess::local_socket::{tokio::prelude::*, ListenerOptions};
        let name = name.map_or_else(default_name, str::to_owned);
        let (reached, _) = send_command("ping", Some(&name), Duration::from_millis(400));
        if reached {
            return Err(IpcError::AlreadyRunning);
        }
        let listener = {
            let _guard = runtime.enter();
            ListenerOptions::new()
                .name(socket_name(&name)?)
                .try_overwrite(true) // a stale socket of a crashed run (nobody answered the ping)
                .create_tokio()?
        };
        let (tx, rx) = mpsc::unbounded_channel::<IpcRequest>();
        let task = runtime.spawn(async move {
            loop {
                match listener.accept().await {
                    Ok(conn) => {
                        tokio::spawn(serve_connection(conn, tx.clone()));
                    }
                    Err(e) => {
                        tracing::warn!("IPC accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        });
        Ok((CommandServer { name, task }, EventStream::new(rx)))
    }

    pub fn stop(self) {}
}

impl Drop for CommandServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The reply for one command line (`ping` and unknown commands never reach the app).
async fn answer(line: &str, requests: &mpsc::UnboundedSender<IpcRequest>) -> String {
    let cmd = line.trim();
    if !COMMANDS.contains(&cmd) {
        return "error: unknown command".to_owned();
    }
    let Some(action) = PttAction::parse(cmd) else {
        return "pong".to_owned();
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if requests.send(IpcRequest::new(action, reply_tx)).is_err() {
        return "error: no answer".to_owned();
    }
    match tokio::time::timeout(APP_ANSWER_TIMEOUT, reply_rx).await {
        Ok(Ok(reply)) => reply,
        _ => "error: no answer".to_owned(),
    }
}

async fn serve_connection(
    conn: interprocess::local_socket::tokio::Stream,
    requests: mpsc::UnboundedSender<IpcRequest>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let mut line = String::new();
    let mut reader = BufReader::new((&conn).take(MAX_LINE));
    match tokio::time::timeout(SERVER_READ_TIMEOUT, reader.read_line(&mut line)).await {
        Ok(Ok(n)) if n > 0 => {}
        _ => return,
    }
    let reply = answer(&line, &requests).await;
    let mut send = &conn;
    let _ = send.write_all(format!("{reply}\n").as_bytes()).await;
    let _ = send.flush().await;
    let _ = send.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_name() -> String {
        format!(
            "x6100-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn parse_only_knows_the_ptt_commands() {
        assert_eq!(PttAction::parse("ptt on"), Some(PttAction::On));
        assert_eq!(PttAction::parse("ptt toggle"), Some(PttAction::Toggle));
        assert_eq!(PttAction::parse("ping"), None);
        assert_eq!(PttAction::parse("power off"), None);
        for a in [PttAction::On, PttAction::Off, PttAction::Toggle] {
            assert_eq!(PttAction::parse(a.as_str()), Some(a));
        }
    }

    #[test]
    fn unknown_commands_are_refused_client_side() {
        assert_eq!(
            send_command("key POWER 1", Some("whatever"), DEFAULT_TIMEOUT),
            (false, "unknown command 'key POWER 1'".into())
        );
    }

    #[test]
    fn round_trip_second_instance_and_not_running() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let name = unique_name();
        let (reached, msg) = send_command("ptt on", Some(&name), DEFAULT_TIMEOUT);
        assert!(!reached && msg.contains("not running"), "{msg}");

        let (server, events) = CommandServer::start(Some(&name), rt.handle()).unwrap();
        assert!(matches!(
            CommandServer::start(Some(&name), rt.handle()),
            Err(IpcError::AlreadyRunning)
        ));
        assert_eq!(
            send_command("ping", Some(&name), DEFAULT_TIMEOUT),
            (true, "pong".into())
        );

        // the "app": answer each request
        let mut rx = events.take_receiver().unwrap();
        rt.spawn(async move {
            while let Some(req) = rx.recv().await {
                req.reply(match req.action {
                    PttAction::On => "ok: transmitting",
                    _ => "ok: receive",
                });
            }
        });
        assert_eq!(
            send_command("ptt on", Some(&name), DEFAULT_TIMEOUT),
            (true, "ok: transmitting".into())
        );
        assert_eq!(
            send_command("ptt off", Some(&name), DEFAULT_TIMEOUT),
            (true, "ok: receive".into())
        );

        // a raw client sending garbage never reaches the app
        let reply = rt.block_on(async {
            use interprocess::local_socket::tokio::{prelude::*, Stream};
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let s = Stream::connect(socket_name(&name).unwrap()).await.unwrap();
            (&s).write_all(b"key POWER 1\n").await.unwrap();
            let mut out = String::new();
            (&s).read_to_string(&mut out).await.unwrap();
            out
        });
        assert_eq!(reply.trim(), "error: unknown command");

        drop(server);
        std::thread::sleep(Duration::from_millis(100));
        let (reached, msg) = send_command("ptt on", Some(&name), DEFAULT_TIMEOUT);
        assert!(!reached && msg.contains("not running"), "{msg}");
    }

    #[test]
    fn dropped_request_answers_no_answer() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let name = unique_name();
        let (_server, events) = CommandServer::start(Some(&name), rt.handle()).unwrap();
        let mut rx = events.take_receiver().unwrap();
        rt.spawn(async move {
            while let Some(req) = rx.recv().await {
                drop(req);
            }
        });
        assert_eq!(
            send_command("ptt toggle", Some(&name), DEFAULT_TIMEOUT),
            (true, "error: no answer".into())
        );
    }
}
