//! `x6100-tci-remote [ADDRESS] [--demo] [--ptt on|off|toggle]`. Port of `app.py`. Owner: D.
//!
//! * `--ptt X`: no window; send `ptt X` over IPC to the running instance, print the reply (stdout if it starts
//!   with "ok", else stderr), exit 0/1.
//! * otherwise: init tracing, spawn the worker (with the RX audio feed), start the IPC server on the worker's
//!   runtime (print a note if another instance owns it), and run the iced app with a [`main_window::Boot`].
//!   `--demo` -> `Startup::Demo` (the app sends `StartDemo` and connects on `DemoReady`), an address ->
//!   `Startup::Address`, else `Startup::LastRadio`.
#![forbid(unsafe_code)]

mod audio;
mod ipc;
mod main_window;
mod settings;
mod spectrum_view;
mod themes;
mod widgets;
mod worker;

use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PttArg {
    On,
    Off,
    Toggle,
}

impl PttArg {
    /// The IPC command line for this action.
    pub fn command(self) -> &'static str {
        match self {
            PttArg::On => ipc::PttAction::On.as_str(),
            PttArg::Off => ipc::PttAction::Off.as_str(),
            PttArg::Toggle => ipc::PttAction::Toggle.as_str(),
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "x6100-tci-remote", version, about = "Desktop remote controller for the Xiegu X6100 and X6200 (TCI)")]
pub struct Cli {
    /// radio address, e.g. 192.168.0.150 or 192.168.0.150:50001
    pub address: Option<String>,
    /// run against a built-in fake radio (no hardware)
    #[arg(long)]
    pub demo: bool,
    /// tell the already running app to key/unkey the radio (use it from an OS keyboard shortcut)
    #[arg(long, value_enum)]
    pub ptt: Option<PttArg>,
}

impl Cli {
    /// What the app does once its window is up.
    pub fn startup(&self) -> main_window::Startup {
        if self.demo {
            main_window::Startup::Demo
        } else if let Some(address) = self.address.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
            main_window::Startup::Address(address.to_owned())
        } else {
            main_window::Startup::LastRadio
        }
    }
}

/// `--ptt`: no window, just talk to the running app.
fn remote_ptt(action: PttArg) -> ExitCode {
    let (reached, reply) = ipc::send_command(action.command(), None, ipc::DEFAULT_TIMEOUT);
    let ok = reached && reply.starts_with("ok");
    if ok {
        println!("{reply}");
        ExitCode::SUCCESS
    } else {
        eprintln!("{reply}");
        ExitCode::FAILURE
    }
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,x6100_remote=info,x6100_core=info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Some(action) = cli.ptt {
        return remote_ptt(action);
    }
    init_logging();

    let feed = audio::RxFeed::new();
    let (worker, events) = match worker::WorkerHandle::spawn(Arc::new(feed.clone())) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("error: cannot start the network worker: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ipc = match ipc::CommandServer::start(None, &worker.runtime()) {
        Ok(server) => Some(server),
        Err(ipc::IpcError::AlreadyRunning) => {
            eprintln!("note: another x6100-tci-remote is already running; --ptt will control that one");
            None
        }
        Err(e) => {
            tracing::warn!("hotkey channel (--ptt) unavailable: {e}");
            None
        }
    };
    let boot = main_window::Boot {
        worker,
        events,
        rx_audio: audio::RxAudio::new(feed),
        ipc,
        settings: settings::Settings::load(),
        startup: cli.startup(),
    };
    let result = main_window::run(boot); // the worker is shut down (unkeyed first) when the app drops it
    let _ = std::io::stdout().flush();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn cli_forms() {
        let c = Cli::try_parse_from(["x6100-tci-remote", "--demo"]).unwrap();
        assert_eq!(c.startup(), main_window::Startup::Demo);
        let c = Cli::try_parse_from(["x6100-tci-remote", "192.168.0.150:50001"]).unwrap();
        assert_eq!(c.startup(), main_window::Startup::Address("192.168.0.150:50001".into()));
        let c = Cli::try_parse_from(["x6100-tci-remote"]).unwrap();
        assert_eq!(c.startup(), main_window::Startup::LastRadio);
        let c = Cli::try_parse_from(["x6100-tci-remote", "--ptt", "toggle"]).unwrap();
        assert_eq!(c.ptt.map(PttArg::command), Some("ptt toggle"));
        assert!(Cli::try_parse_from(["x6100-tci-remote", "--ptt", "power"]).is_err());
    }
}
