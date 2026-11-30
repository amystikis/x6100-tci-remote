//! Text messages of the OpenX6X00 panel server (port 50002) that describe the radio, not the RF.
//! Port of `panelinfo.py`. Owner: C.
//!
//! One message per text frame, `<kind> <payload>`: hello, bands, plan, spots, state, ft8, cw, role, ctl, t,
//! volmax, pwrmax. Anything not understood is ignored (apply returns `None`, nothing changes).

use serde_json::{Map, Value};

pub const PLAN_CW: i32 = 0;
pub const PLAN_DIGITAL: i32 = 1;
pub const PLAN_PHONE: i32 = 2;
pub const PLAN_OTHER: i32 = 3;
pub const CW_HISTORY_MAX: usize = 4000;
/// CW pitch used when the radio's state has no valid `kt` (100..=2000 Hz).
pub const DEFAULT_CW_PITCH: i64 = 700;

/// What a panel line updated (Python returned the kind string; see [`InfoKind::as_str`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InfoKind {
    Hello,
    Bands,
    Plan,
    Spots,
    State,
    Ft8,
    Cw,
    Role,
    Ctl,
    /// `t <power W> <swr> <alc>` TX meter line.
    TxMeter,
    VolMax,
    PwrMax,
}

impl InfoKind {
    pub const ALL: [InfoKind; 12] = [
        InfoKind::Hello,
        InfoKind::Bands,
        InfoKind::Plan,
        InfoKind::Spots,
        InfoKind::State,
        InfoKind::Ft8,
        InfoKind::Cw,
        InfoKind::Role,
        InfoKind::Ctl,
        InfoKind::TxMeter,
        InfoKind::VolMax,
        InfoKind::PwrMax,
    ];

    /// "hello", "bands", "plan", "spots", "state", "ft8", "cw", "role", "ctl", "t", "volmax", "pwrmax".
    pub fn as_str(self) -> &'static str {
        match self {
            InfoKind::Hello => "hello",
            InfoKind::Bands => "bands",
            InfoKind::Plan => "plan",
            InfoKind::Spots => "spots",
            InfoKind::State => "state",
            InfoKind::Ft8 => "ft8",
            InfoKind::Cw => "cw",
            InfoKind::Role => "role",
            InfoKind::Ctl => "ctl",
            InfoKind::TxMeter => "t",
            InfoKind::VolMax => "volmax",
            InfoKind::PwrMax => "pwrmax",
        }
    }

    /// Inverse of [`InfoKind::as_str`].
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }
}

impl std::fmt::Display for InfoKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Spot {
    pub freq: i64,
    pub call: String,
    pub mode: String,
    /// minutes (inferred)
    pub age: i64,
    pub spotter: String,
    pub comment: String,
    pub alert: bool,
}

impl Spot {
    /// A spot with only frequency, call and mode (the Python positional constructor `Spot(f, call, mode)`).
    pub fn new(freq: i64, call: impl Into<String>, mode: impl Into<String>) -> Self {
        Spot {
            freq,
            call: call.into(),
            mode: mode.into(),
            ..Default::default()
        }
    }

    /// "CALL  MODE  7043.0 kHz" + optional comment line + optional "spotted by X, N min ago" line.
    pub fn describe(&self) -> String {
        let mut bits = vec![format!(
            "{}  {}  {:.1} kHz",
            self.call,
            self.mode,
            self.freq as f64 / 1000.0
        )];
        if !self.comment.is_empty() {
            bits.push(self.comment.clone());
        }
        if !self.spotter.is_empty() {
            bits.push(format!("spotted by {}, {} min ago", self.spotter, self.age));
        }
        bits.join("\n")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanSegment {
    pub lo: i64,
    pub hi: i64,
    /// PLAN_CW / PLAN_DIGITAL / PLAN_PHONE / PLAN_OTHER (other values possible, treated as other)
    pub kind: i32,
}

impl PlanSegment {
    pub fn new(lo: i64, hi: i64, kind: i32) -> Self {
        PlanSegment { lo, hi, kind }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandInfo {
    pub name: String,
    pub lo: i64,
    pub hi: i64,
}

/// One entry of the status strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusItem {
    pub label: String,
    pub value: String,
    pub highlighted: bool,
}

/// Add a message of the radio's CW decoder to the history without duplicating text (handles both increments
/// and whole-buffer messages). Exact port of Python `merge_cw` (character-based, not byte-based).
pub fn merge_cw(history: &str, new: &str) -> String {
    if history.is_empty() {
        return new.to_owned();
    }
    let h: Vec<char> = history.chars().collect();
    let n: Vec<char> = new.chars().collect();
    // Python: `new in history[-len(new) - 8:] and len(new) >= 3`
    let tail_start = h.len().saturating_sub(n.len() + 8);
    let tail: String = h[tail_start..].iter().collect();
    if n.len() >= 3 && tail.contains(new) {
        return history.to_owned();
    }
    for k in (1..=h.len().min(n.len())).rev() {
        if h.ends_with(&n[..k]) && (k >= 4 || k == h.len()) {
            return keep_last(h.iter().chain(&n[k..]));
        }
    }
    keep_last(h.iter().chain(&n))
}

/// The last [`CW_HISTORY_MAX`] characters.
fn keep_last<'a>(chars: impl Iterator<Item = &'a char>) -> String {
    let all: Vec<char> = chars.copied().collect();
    all[all.len().saturating_sub(CW_HISTORY_MAX)..].iter().collect()
}

// ---- Python-like conversions of JSON values (int(), float(), str(), bool()) -------------------------------

/// Python `int(v)` for a JSON value (None where Python would raise).
fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| {
            let f = n.as_f64()?;
            (f.is_finite() && f.abs() < 9.2e18).then(|| f.trunc() as i64)
        }),
        Value::String(s) => parse_py_int(s),
        _ => None,
    }
}

/// Python `int(text)`: surrounding whitespace allowed, optional sign, digits (and single underscores between them).
fn parse_py_int(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.starts_with('_') || t.ends_with('_') || t.contains("__") {
        return None;
    }
    t.replace('_', "").parse().ok()
}

/// Python `float(text)`.
fn parse_py_float(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.starts_with('_') || t.ends_with('_') || t.contains("__") {
        return None;
    }
    t.replace('_', "").parse().ok()
}

/// Python `str(v)`.
fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Python `bool(v)` (truthiness).
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `isinstance(v, (int, float))` -> the number (bool counts as int, as in Python).
fn py_number(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// Python iteration over a decoded JSON value in a list comprehension: lists yield their items; an empty
/// string/object yields nothing; anything else would fail on the first element (or is not iterable).
fn py_items(v: &Value) -> Option<&[Value]> {
    match v {
        Value::Array(a) => Some(a),
        Value::String(s) if s.is_empty() => Some(&[]),
        Value::Object(o) if o.is_empty() => Some(&[]),
        _ => None,
    }
}

fn get<'a>(obj: &'a Value, key: &str) -> Option<&'a Value> {
    obj.as_object()?.get(key)
}

#[derive(Debug, Clone, PartialEq)]
pub struct PanelInfo {
    pub hello: String,
    pub bands: Vec<BandInfo>,
    pub plan: Vec<PlanSegment>,
    pub spots: Vec<Spot>,
    /// `state` JSON objects merged key by key (`dict.update`).
    pub state: Map<String, Value>,
    pub ft8: Map<String, Value>,
    pub cw_text: String,
    pub volmax: i64,
    pub pwrmax: i64,
    pub tx_power: f64,
    pub tx_swr: f64,
    pub tx_alc: f64,
    /// "view" until paired; then "operate" or "admin".
    pub role: String,
    pub tx_allowed: bool,
    pub role_name: String,
    pub ctl_who: String,
}

impl Default for PanelInfo {
    /// role "view", tx_swr 1.0, everything else empty/zero.
    fn default() -> Self {
        PanelInfo {
            hello: String::new(),
            bands: Vec::new(),
            plan: Vec::new(),
            spots: Vec::new(),
            state: Map::new(),
            ft8: Map::new(),
            cw_text: String::new(),
            volmax: 0,
            pwrmax: 0,
            tx_power: 0.0,
            tx_swr: 1.0,
            tx_alc: 0.0,
            role: "view".into(),
            tx_allowed: false,
            role_name: String::new(),
            ctl_who: String::new(),
        }
    }
}

impl PanelInfo {
    /// Update from one text line; return what changed, or `None` (unknown kind or a parse error: no change).
    pub fn apply(&mut self, line: &str) -> Option<InfoKind> {
        let (kind, payload) = line.split_once(' ').unwrap_or((line, ""));
        let kind = InfoKind::from_name(kind)?;
        match kind {
            InfoKind::Hello => self.hello = payload.to_owned(),
            InfoKind::Bands => {
                let v: Value = serde_json::from_str(payload).ok()?;
                let bands = py_items(&v)?
                    .iter()
                    .map(|b| {
                        Some(BandInfo {
                            name: py_str(get(b, "n")?),
                            lo: py_int(get(b, "a")?)?,
                            hi: py_int(get(b, "b")?)?,
                        })
                    })
                    .collect::<Option<Vec<_>>>()?;
                self.bands = bands;
            }
            InfoKind::Plan => {
                let v: Value = serde_json::from_str(payload).ok()?;
                let plan = py_items(&v)?
                    .iter()
                    .map(|s| {
                        let a = s.as_array()?;
                        let kind = py_int(a.get(2)?)?;
                        Some(PlanSegment {
                            lo: py_int(a.first()?)?,
                            hi: py_int(a.get(1)?)?,
                            kind: i32::try_from(kind).ok()?,
                        })
                    })
                    .collect::<Option<Vec<_>>>()?;
                self.plan = plan;
            }
            InfoKind::Spots => {
                let v: Value = serde_json::from_str(payload).ok()?;
                let text = |s: &Value, key: &str| get(s, key).map(py_str).unwrap_or_default();
                let spots = py_items(&v)?
                    .iter()
                    .map(|s| {
                        Some(Spot {
                            freq: py_int(get(s, "f")?)?,
                            call: text(s, "c"),
                            mode: text(s, "m"),
                            age: match get(s, "a") {
                                Some(a) => py_int(a)?,
                                None => 0,
                            },
                            spotter: text(s, "s"),
                            comment: text(s, "k"),
                            alert: get(s, "al").is_some_and(py_truthy),
                        })
                    })
                    .collect::<Option<Vec<_>>>()?;
                self.spots = spots;
            }
            InfoKind::State => {
                let Value::Object(map) = serde_json::from_str::<Value>(payload).ok()? else {
                    return None;
                };
                self.state.extend(map);
            }
            InfoKind::Ft8 => {
                let Value::Object(map) = serde_json::from_str::<Value>(payload).ok()? else {
                    return None;
                };
                self.ft8 = map;
            }
            InfoKind::Cw => {
                let v: Value = serde_json::from_str(payload).ok()?;
                self.cw_text = merge_cw(&self.cw_text, &py_str(&v));
            }
            InfoKind::Role => {
                let parts: Vec<&str> = payload.split_whitespace().collect();
                let role = (*parts.first()?).to_owned();
                self.role = role;
                self.tx_allowed = parts.get(1) == Some(&"1");
                self.role_name = if parts.len() > 2 {
                    parts[2..].join(" ").replacen('-', "", 1)
                } else {
                    String::new()
                };
            }
            InfoKind::Ctl => self.ctl_who = payload.split_whitespace().next().unwrap_or("").to_owned(),
            InfoKind::TxMeter => {
                let vals: Vec<&str> = payload.split_whitespace().take(3).collect();
                if vals.len() != 3 {
                    return None;
                }
                let p = parse_py_float(vals[0])?;
                let swr = parse_py_float(vals[1])?;
                let alc = parse_py_float(vals[2])?;
                (self.tx_power, self.tx_swr, self.tx_alc) = (p, swr, alc);
            }
            InfoKind::VolMax => self.volmax = parse_py_int(payload)?,
            InfoKind::PwrMax => self.pwrmax = parse_py_int(payload)?,
        }
        Some(kind)
    }

    pub fn spots_in(&self, lo: f64, hi: f64) -> Vec<&Spot> {
        self.spots
            .iter()
            .filter(|s| lo <= s.freq as f64 && s.freq as f64 <= hi)
            .collect()
    }

    /// CW pitch in Hz: `kt` from the panel state if numeric and 100..=2000, else [`DEFAULT_CW_PITCH`].
    pub fn cw_pitch(&self) -> i64 {
        match self.state.get("kt").and_then(py_number) {
            Some(kt) if (100.0..=2000.0).contains(&kt) => kt.trunc() as i64,
            _ => DEFAULT_CW_PITCH,
        }
    }

    /// `bat` if numeric and >= 0.
    pub fn battery(&self) -> Option<i64> {
        match self.state.get("bat").and_then(py_number) {
            Some(b) if b >= 0.0 => Some(b.trunc() as i64),
            _ => None,
        }
    }

    /// PRE ATT NB NR SQL RFG PWR ATU (+ BAT), only for fields the radio reported.
    pub fn status_items(&self) -> Vec<StatusItem> {
        let s = &self.state;
        let mut items = Vec::new();
        let mut add = |label: &str, key: &str, watts: bool, zero_off: bool| {
            let Some(v) = s.get(key) else { return };
            let on = py_truthy(v);
            let value = if zero_off && !on {
                "off".to_owned()
            } else if watts {
                // Python "%g W" % v
                match py_number(v) {
                    Some(n) => format!("{} W", crate::tci::protocol::Arg::Float(n)),
                    None => py_str(v),
                }
            } else {
                py_str(v)
            };
            items.push(StatusItem {
                label: label.to_owned(),
                value,
                highlighted: on,
            });
        };
        add("PRE", "pre", false, true);
        add("ATT", "att", false, true);
        add("NB", "nb", false, true);
        add("NR", "nr", false, true);
        add("SQL", "sql", false, true);
        add("RFG", "rfg", false, false);
        add("PWR", "pwr", true, false);
        add("ATU", "atu", false, true);
        if let Some(bat) = self.battery() {
            items.push(StatusItem {
                label: "BAT".into(),
                value: format!("{bat}%"),
                highlighted: bat < 20,
            });
        }
        items
    }

    pub fn is_paired(&self) -> bool {
        self.role == "operate" || self.role == "admin"
    }
}
