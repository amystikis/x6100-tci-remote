//! Core of x6100-tci-remote: the TCI client stack, the panel-server client (with its outbound allowlist),
//! panel text decoding, CW tuning math, WAV helpers, the automatic mode rules and the fake radio.
//!
//! This crate has **no GUI dependencies**; everything here is testable headless (CI `core` job).
#![forbid(unsafe_code)]

pub mod audiofile;
pub mod automode;
pub mod cwtuner;
pub mod fakeradio;
pub mod panelinfo;
pub mod spectrum;
pub mod tci;
