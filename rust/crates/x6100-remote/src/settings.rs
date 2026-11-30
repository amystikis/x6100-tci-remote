//! Persistent settings: saved radios, band memory, pairing keys, window state, flags and choices. Port of
//! `gui/settings.py` (QSettings -> a TOML file in the per-user config dir from `directories`). Owner: D.
//!
//! The App holds one [`Settings`], mutates it and calls [`Settings::save`] when something changed (Python wrote
//! each value immediately; saving on every change keeps that behaviour). The file holds pairing keys, so on Unix
//! it is written with mode 0600. Unknown/missing keys fall back to defaults; a corrupt file is ignored (logged).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_PORT: u16 = 50001;
pub const PANEL_PORT: u16 = 50002;
pub const MAX_RADIOS: usize = 12;
pub const FILE_NAME: &str = "settings.toml";

/// Band memory entry: last frequency and mode used on a band (Python `[hz, mode]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandMemory {
    pub hz: i64,
    pub mode: String,
}

/// Saved window placement (Python stored Qt's opaque geometry blob).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowGeometry {
    pub width: f32,
    pub height: f32,
    pub x: Option<f32>,
    pub y: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Most recent first, at most MAX_RADIOS.
    pub radios: Vec<String>,
    /// band name ("40") -> memory
    pub band_memory: BTreeMap<String, BandMemory>,
    pub show_spectrum: bool,
    /// host -> pairing key of that radio's panel server
    pub panel_tokens: BTreeMap<String, String>,
    pub window: Option<WindowGeometry>,
    /// Python `flag_<name>` (e.g. "auto_mode", "ptt_key", "cw_tuner", "show_<group>")
    pub flags: BTreeMap<String, bool>,
    /// Python `choice_<name>` (e.g. "theme", "ptt_key", "waterfall_scheme", "spot_scheme", "spectrum_scheme",
    /// "nf_auto", "nf_offset", "nf_contrast", "tr_auto", "tr_offset", "rec_dir", "play_dir")
    pub choices: BTreeMap<String, String>,
}

impl Default for Settings {
    /// show_spectrum true, everything else empty.
    fn default() -> Self {
        Self {
            radios: Vec::new(),
            band_memory: BTreeMap::new(),
            show_spectrum: true,
            panel_tokens: BTreeMap::new(),
            window: None,
            flags: BTreeMap::new(),
            choices: BTreeMap::new(),
        }
    }
}

impl Settings {
    /// `<config dir>/x6100-tci-remote/settings.toml` (None if no home directory).
    pub fn path() -> Option<PathBuf> {
        directories::ProjectDirs::from("", "", "x6100-tci-remote").map(|d| d.config_dir().join(FILE_NAME))
    }

    /// Load from [`Settings::path`]; defaults if missing or unreadable.
    pub fn load() -> Self {
        match Self::path() {
            Some(path) => Self::load_from(&path),
            None => Self::default(),
        }
    }

    /// Load from `path`; defaults if missing or unreadable (a corrupt file is logged and ignored).
    pub fn load_from(path: &Path) -> Self {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                tracing::warn!("cannot read {}: {e}; using defaults", path.display());
                return Self::default();
            }
        };
        match toml::from_str(&text) {
            Ok(settings) => settings,
            Err(e) => {
                tracing::warn!("ignoring unreadable settings file {}: {e}", path.display());
                Self::default()
            }
        }
    }

    /// Write to `path` atomically (temp file in the same directory + rename), mode 0600 on Unix.
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let text = toml::to_string(self).map_err(std::io::Error::other)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp_name = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| FILE_NAME.into());
        tmp_name.push(format!(".tmp{}", std::process::id()));
        let tmp = path.with_file_name(tmp_name);
        let result = (|| {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600); // the file holds pairing keys
            }
            let mut file = options.open(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?; // also if tmp already existed
            }
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Move `text` to the front (deduplicated), keep MAX_RADIOS.
    pub fn remember_radio(&mut self, text: &str) {
        self.radios.retain(|r| r != text);
        self.radios.insert(0, text.to_owned());
        self.radios.truncate(MAX_RADIOS);
    }

    /// Pairing key for the radio at `url` (keyed by host), "" if none.
    pub fn panel_token(&self, url: &str) -> String {
        self.panel_tokens.get(&host_of(url)).cloned().unwrap_or_default()
    }

    pub fn set_panel_token(&mut self, url: &str, token: &str) {
        self.panel_tokens.insert(host_of(url), token.to_owned());
    }

    pub fn flag(&self, name: &str, default: bool) -> bool {
        self.flags.get(name).copied().unwrap_or(default)
    }

    pub fn set_flag(&mut self, name: &str, on: bool) {
        self.flags.insert(name.to_owned(), on);
    }

    pub fn choice(&self, name: &str, default: &str) -> String {
        self.choices.get(name).cloned().unwrap_or_else(|| default.to_owned())
    }

    pub fn set_choice(&mut self, name: &str, value: &str) {
        self.choices.insert(name.to_owned(), value.to_owned());
    }
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// "192.168.0.150" -> "ws://192.168.0.150:50001/"; also accepts host:port and ws:// / wss:// URLs.
pub fn parse_target(text: &str) -> String {
    let t = text.trim();
    if t.starts_with("ws://") || t.starts_with("wss://") {
        let rest = t.split_once("://").map_or("", |(_, r)| r);
        return if t.ends_with('/') || rest.contains('/') {
            t.to_owned()
        } else {
            format!("{t}/")
        };
    }
    let (host, port) = match t.split_once(':') {
        Some((host, port)) if is_ascii_digits(port) => (host, port.to_owned()),
        Some((host, _)) => (host, DEFAULT_PORT.to_string()),
        None => (t, DEFAULT_PORT.to_string()),
    };
    format!("ws://{host}:{port}/")
}

/// Same host as the TCI URL, panel port: ws://host:50001/ -> ws://host:50002/.
pub fn panel_url_for(tci_url: &str, port: u16) -> String {
    let (scheme, rest) = tci_url.split_once("://").unwrap_or((tci_url, ""));
    let hostport = rest.split('/').next().unwrap_or("");
    let host = hostport.rsplit_once(':').map_or(hostport, |(h, _)| h);
    format!("{scheme}://{host}:{port}/")
}

/// Host part of a URL (Python `_host_of`).
pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let hostport = rest.split('/').next().unwrap_or("");
    hostport.rsplit_once(':').map_or(hostport, |(h, _)| h).to_owned()
}

/// One DNS label: `[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?`.
fn valid_label(label: &str) -> bool {
    let b = label.as_bytes();
    let alnum = |c: &u8| c.is_ascii_alphanumeric();
    match b.len() {
        0 => false,
        1 => alnum(&b[0]),
        2..=63 => alnum(&b[0]) && alnum(&b[b.len() - 1]) && b.iter().all(|c| alnum(c) || *c == b'-'),
        _ => false,
    }
}

/// host, host:port or a ws:// URL, where host is an IPv4 address or a hostname (Python
/// `MainWindow.valid_radio_address`).
pub fn valid_radio_address(text: &str) -> bool {
    let mut t = text.trim();
    if t.starts_with("ws://") || t.starts_with("wss://") {
        let rest = t.split_once("://").map_or("", |(_, r)| r);
        t = rest.split('/').next().unwrap_or("");
    }
    let host = match t.split_once(':') {
        Some((host, port)) => {
            if !(is_ascii_digits(port) && port.parse::<u64>().is_ok_and(|p| p > 0 && p < 65536)) {
                return false;
            }
            host
        }
        None => t,
    };
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() == 4 && parts.iter().all(|p| is_ascii_digits(p)) {
        return parts.iter().all(|p| p.parse::<u64>().is_ok_and(|n| n <= 255));
    }
    parts.iter().all(|p| valid_label(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_target_forms() {
        assert_eq!(parse_target("192.168.0.150"), "ws://192.168.0.150:50001/");
        assert_eq!(parse_target(" 192.168.0.150:50005 "), "ws://192.168.0.150:50005/");
        assert_eq!(parse_target("radio:abc"), "ws://radio:50001/");
        assert_eq!(parse_target("radio:"), "ws://radio:50001/");
        assert_eq!(parse_target("ws://radio:1234"), "ws://radio:1234/");
        assert_eq!(parse_target("ws://radio:1234/x"), "ws://radio:1234/x");
        assert_eq!(parse_target("wss://radio/"), "wss://radio/");
    }

    #[test]
    fn panel_url_and_host() {
        assert_eq!(
            panel_url_for("ws://192.168.0.150:50001/", PANEL_PORT),
            "ws://192.168.0.150:50002/"
        );
        assert_eq!(
            panel_url_for("ws://radio.local/", PANEL_PORT),
            "ws://radio.local:50002/"
        );
        assert_eq!(host_of("ws://radio.local:50001/"), "radio.local");
        assert_eq!(host_of("ws://radio.local/"), "radio.local");
        assert_eq!(host_of("1.2.3.4:5"), "1.2.3.4");
    }

    #[test]
    fn radio_address_validation() {
        let ok = valid_radio_address;
        assert!(ok("192.168.0.150") && ok("192.168.0.150:50001") && ok("ws://radio.local:50001/") && ok("x6100"));
        assert!(!ok("") && !ok("999.1.1.1") && !ok("1.2.3.4:99999") && !ok("bad host") && !ok("a..b"));
        assert!(!ok("host:0") && !ok("host:") && !ok("-bad") && !ok("not a valid address!"));
    }

    #[test]
    fn radios_tokens_and_round_trip() {
        let mut s = Settings::default();
        assert!(s.show_spectrum);
        for i in 0..15 {
            s.remember_radio(&format!("10.0.0.{i}"));
        }
        s.remember_radio("10.0.0.5");
        assert_eq!(s.radios.len(), MAX_RADIOS);
        assert_eq!(s.radios[0], "10.0.0.5");
        assert_eq!(s.radios.iter().filter(|r| *r == "10.0.0.5").count(), 1);
        s.set_panel_token("ws://10.0.0.1:50001/", "abc");
        assert_eq!(s.panel_token("ws://10.0.0.1:50002/"), "abc");
        assert_eq!(s.panel_token("ws://10.0.0.2:50002/"), "");
        s.band_memory.insert(
            "40".into(),
            BandMemory {
                hz: 7_074_000,
                mode: "usb".into(),
            },
        );
        s.set_flag("auto_mode", false);
        s.set_choice("theme", "dark");
        s.window = Some(WindowGeometry {
            width: 1000.0,
            height: 700.0,
            x: None,
            y: Some(3.0),
        });

        let dir = std::env::temp_dir().join(format!("x6100-settings-test-{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        s.save_to(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let back = Settings::load_from(&path);
        assert_eq!(back, s);
        assert!(!back.flag("auto_mode", true) && back.flag("other", true));
        assert_eq!(back.choice("theme", "x"), "dark");

        std::fs::write(&path, "radios = [[[ not toml").unwrap();
        assert_eq!(Settings::load_from(&path), Settings::default());
        std::fs::write(&path, "show_spectrum = false").unwrap();
        let partial = Settings::load_from(&path);
        assert!(!partial.show_spectrum && partial.radios.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
