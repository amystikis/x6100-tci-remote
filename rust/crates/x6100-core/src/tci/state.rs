//! Radio state model, updated from incoming TCI commands. Port of `tci/state.py`. Owner: A.

use std::collections::BTreeMap;

use super::protocol::Command;

/// Which part of [`RadioState`] a command changed (Python returned a string; see [`StateField::as_str`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StateField {
    Protocol,
    Device,
    ReceiveOnly,
    VfoLimits,
    IfLimits,
    Modulations,
    AudioSampleRate,
    Vfo,
    Mode,
    Filter,
    Agc,
    RitEnable,
    RitOffset,
    Split,
    Lock,
    RxEnable,
    TxEnable,
    Drive,
    Trx,
    Smeter,
    TxSensors,
    Ready,
}

impl StateField {
    /// The string the Python code returned: "vfo", "mode", "filter", "agc", "smeter", "ready", else the
    /// command name ("protocol", "modulations_list", "audio_samplerate", "split_enable", ...).
    pub fn as_str(self) -> &'static str {
        match self {
            StateField::Protocol => "protocol",
            StateField::Device => "device",
            StateField::ReceiveOnly => "receive_only",
            StateField::VfoLimits => "vfo_limits",
            StateField::IfLimits => "if_limits",
            StateField::Modulations => "modulations_list",
            StateField::AudioSampleRate => "audio_samplerate",
            StateField::Vfo => "vfo",
            StateField::Mode => "mode",
            StateField::Filter => "filter",
            StateField::Agc => "agc",
            StateField::RitEnable => "rit_enable",
            StateField::RitOffset => "rit_offset",
            StateField::Split => "split_enable",
            StateField::Lock => "lock",
            StateField::RxEnable => "rx_enable",
            StateField::TxEnable => "tx_enable",
            StateField::Drive => "drive",
            StateField::Trx => "trx",
            StateField::Smeter => "smeter",
            StateField::TxSensors => "tx_sensors",
            StateField::Ready => "ready",
        }
    }
}

impl std::fmt::Display for StateField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RadioState {
    pub device: String,
    pub protocol: String,
    pub receive_only: bool,
    pub ready: bool,
    pub vfo_limits: (i64, i64),
    pub if_limits: (i64, i64),
    pub modulations: Vec<String>,
    pub audio_sample_rate: u32,
    /// channel -> Hz (starts as {0: 0, 1: 0})
    pub vfo: BTreeMap<i64, i64>,
    pub mode: String,
    pub filter_lo: i64,
    pub filter_hi: i64,
    pub agc: String,
    pub rit_enable: bool,
    pub rit_offset: i64,
    pub split: bool,
    pub lock: bool,
    pub rx_enable: bool,
    pub tx_enable: bool,
    pub drive: i64,
    pub trx: bool,
    pub smeter_dbm: f64,
    pub tx_sensors: Vec<f64>,
}

impl Default for RadioState {
    /// Python defaults: audio_sample_rate 48000, vfo {0:0,1:0}, rx/tx_enable true, smeter_dbm -140.
    fn default() -> Self {
        Self {
            device: String::new(),
            protocol: String::new(),
            receive_only: false,
            ready: false,
            vfo_limits: (0, 0),
            if_limits: (0, 0),
            modulations: Vec::new(),
            audio_sample_rate: 48000,
            vfo: BTreeMap::from([(0, 0), (1, 0)]),
            mode: String::new(),
            filter_lo: 0,
            filter_hi: 0,
            agc: String::new(),
            rit_enable: false,
            rit_offset: 0,
            split: false,
            lock: false,
            rx_enable: true,
            tx_enable: true,
            drive: 0,
            trx: false,
            smeter_dbm: -140.0,
            tx_sensors: Vec::new(),
        }
    }
}

impl RadioState {
    /// VFO A of receiver 0.
    pub fn freq(&self) -> i64 {
        self.vfo.get(&0).copied().unwrap_or(0)
    }

    /// Update from one command; return the changed field (or `None` for unknown / other receivers).
    pub fn apply(&mut self, c: &Command) -> Option<StateField> {
        // Most per-receiver commands are only taken for receiver 0.
        let rx0 = || c.int(0, 0) == 0;
        let field = match c.name.as_str() {
            "protocol" => {
                self.protocol = c.args.join(",");
                StateField::Protocol
            }
            "device" => {
                self.device = c.str(0, "").to_owned();
                StateField::Device
            }
            "receive_only" => {
                self.receive_only = c.bool(0, false);
                StateField::ReceiveOnly
            }
            "vfo_limits" => {
                self.vfo_limits = (c.int(0, 0), c.int(1, 0));
                StateField::VfoLimits
            }
            "if_limits" => {
                self.if_limits = (c.int(0, 0), c.int(1, 0));
                StateField::IfLimits
            }
            "modulations_list" => {
                self.modulations = c.args.iter().filter(|a| !a.is_empty()).cloned().collect();
                StateField::Modulations
            }
            "audio_samplerate" => {
                self.audio_sample_rate = c.int(0, 48000).clamp(0, i64::from(u32::MAX)) as u32;
                StateField::AudioSampleRate
            }
            // vfo:rx,channel,hz
            "vfo" if rx0() => {
                self.vfo.insert(c.int(1, 0), c.int(2, 0));
                StateField::Vfo
            }
            "modulation" if rx0() => {
                self.mode = c.str(1, "").to_lowercase();
                StateField::Mode
            }
            "rx_filter_band" if rx0() => {
                self.filter_lo = c.int(1, 0);
                self.filter_hi = c.int(2, 0);
                StateField::Filter
            }
            "agc_mode" if rx0() => {
                self.agc = c.str(1, "").to_lowercase();
                StateField::Agc
            }
            "rit_enable" if rx0() => {
                self.rit_enable = c.bool(1, false);
                StateField::RitEnable
            }
            "rit_offset" if rx0() => {
                self.rit_offset = c.int(1, 0);
                StateField::RitOffset
            }
            "split_enable" if rx0() => {
                self.split = c.bool(1, false);
                StateField::Split
            }
            "lock" if rx0() => {
                self.lock = c.bool(1, false);
                StateField::Lock
            }
            "rx_enable" if rx0() => {
                self.rx_enable = c.bool(1, false);
                StateField::RxEnable
            }
            "tx_enable" if rx0() => {
                self.tx_enable = c.bool(1, false);
                StateField::TxEnable
            }
            // the radio sends drive:rx,value
            "drive" => {
                self.drive = if c.args.len() > 1 { c.int(1, 0) } else { c.int(0, 0) };
                StateField::Drive
            }
            "trx" if rx0() => {
                self.trx = c.bool(1, false);
                StateField::Trx
            }
            // rx_smeter:rx,channel,dbm
            "rx_smeter" if rx0() => {
                self.smeter_dbm = c.float(2, self.smeter_dbm);
                StateField::Smeter
            }
            "tx_sensors" if rx0() => {
                self.tx_sensors = (1..c.args.len()).map(|i| c.float(i, 0.0)).collect();
                StateField::TxSensors
            }
            "ready" => {
                self.ready = true;
                StateField::Ready
            }
            _ => return None,
        };
        Some(field)
    }
}
