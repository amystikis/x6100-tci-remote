//! TCI text protocol: commands look like `name:arg1,arg2;` and several may share one WebSocket text frame.
//! Booleans are `true`/`false`. Port of `tci/protocol.py`. Owner: A.

use std::fmt;

/// One parsed TCI command. `name` is lower-cased and trimmed; `args` are trimmed strings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Command {
    pub name: String,
    pub args: Vec<String>,
}

impl Command {
    pub fn new(name: impl Into<String>, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self { name: name.into(), args: args.into_iter().map(Into::into).collect() }
    }

    /// `int(float(args[i]))`, or `default` if missing/unparsable.
    pub fn int(&self, i: usize, default: i64) -> i64 {
        match self.args.get(i).and_then(|a| py_float(a)) {
            // Python's int() of inf/nan raises; treat it like an unparsable value.
            Some(v) if v.is_finite() => v.trunc() as i64,
            _ => default,
        }
    }

    /// `float(args[i])`, or `default` if missing/unparsable.
    pub fn float(&self, i: usize, default: f64) -> f64 {
        self.args.get(i).and_then(|a| py_float(a)).unwrap_or(default)
    }

    /// `args[i].trim().to_lowercase() == "true"`, or `default` if missing.
    pub fn bool(&self, i: usize, default: bool) -> bool {
        self.args.get(i).map_or(default, |a| a.trim().to_lowercase() == "true")
    }

    pub fn str<'a>(&'a self, i: usize, default: &'a str) -> &'a str {
        self.args.get(i).map_or(default, String::as_str)
    }
}

impl fmt::Display for Command {
    /// Same as `format_command(name, args as Arg::Str)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let args: Vec<Arg> = self.args.iter().map(|a| Arg::Str(a.clone())).collect();
        f.write_str(&format_command(&self.name, &args))
    }
}

/// Python `float(s)`: surrounding whitespace allowed, accepts `inf`/`nan`/`infinity` (any case) and
/// `_` digit separators between digits.
fn py_float(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if t.contains('_') {
        // Python only allows a single underscore between two digits.
        let b = t.as_bytes();
        for (k, &c) in b.iter().enumerate() {
            if c == b'_'
                && !(k > 0 && k + 1 < b.len() && b[k - 1].is_ascii_digit() && b[k + 1].is_ascii_digit())
            {
                return None;
            }
        }
        return t.replace('_', "").parse().ok();
    }
    t.parse().ok()
}

/// C/Python `"%g" % v` (6 significant digits).
fn format_g(v: f64) -> String {
    if v.is_nan() {
        return "nan".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if v == 0.0 {
        return if v.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    const P: i32 = 6;
    // Exponent after rounding to P significant digits.
    let sci = format!("{:.*e}", (P - 1) as usize, v);
    let (mant, exp) = sci.split_once('e').expect("exponent format");
    let x: i32 = exp.parse().expect("exponent");
    if (-4..P).contains(&x) {
        let fixed = format!("{:.*}", (P - 1 - x) as usize, v);
        strip_zeros(&fixed).to_owned()
    } else {
        let sign = if x < 0 { '-' } else { '+' };
        format!("{}e{}{:02}", strip_zeros(mant), sign, x.abs())
    }
}

fn strip_zeros(s: &str) -> &str {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        s
    }
}

/// A typed argument for [`format_command`] (Python formatted `bool`, `float` (`%g`), `int` and `str`).
#[derive(Debug, Clone, PartialEq)]
pub enum Arg {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
}

impl fmt::Display for Arg {
    /// bool -> `true`/`false`, float -> `%g`, others as is.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Arg::Int(v) => write!(f, "{v}"),
            Arg::Float(v) => f.write_str(&format_g(*v)),
            Arg::Bool(v) => f.write_str(if *v { "true" } else { "false" }),
            Arg::Str(v) => f.write_str(v),
        }
    }
}

impl From<i64> for Arg {
    fn from(v: i64) -> Self {
        Arg::Int(v)
    }
}
impl From<i32> for Arg {
    fn from(v: i32) -> Self {
        Arg::Int(v.into())
    }
}
impl From<u32> for Arg {
    fn from(v: u32) -> Self {
        Arg::Int(v.into())
    }
}
impl From<f64> for Arg {
    fn from(v: f64) -> Self {
        Arg::Float(v)
    }
}
impl From<bool> for Arg {
    fn from(v: bool) -> Self {
        Arg::Bool(v)
    }
}
impl From<&str> for Arg {
    fn from(v: &str) -> Self {
        Arg::Str(v.to_owned())
    }
}
impl From<String> for Arg {
    fn from(v: String) -> Self {
        Arg::Str(v)
    }
}

/// Build an `Vec<Arg>` from mixed values: `tci_args![0, true, "tci"]`.
#[macro_export]
macro_rules! tci_args {
    ($($a:expr),* $(,)?) => { ::std::vec::Vec::<$crate::tci::protocol::Arg>::from([$($crate::tci::protocol::Arg::from($a)),*]) };
}

/// Split one text frame into commands. Empty fragments are skipped.
pub fn parse_commands(text: &str) -> Vec<Command> {
    text.split(';')
        .map(str::trim)
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| match chunk.split_once(':') {
            Some((name, rest)) => Command {
                name: name.trim().to_lowercase(),
                args: rest.split(',').map(|a| a.trim().to_owned()).collect(),
            },
            None => Command { name: chunk.trim().to_lowercase(), args: Vec::new() },
        })
        .collect()
}

/// `name;` with no args, else `name:a,b,c;`.
pub fn format_command(name: &str, args: &[Arg]) -> String {
    if args.is_empty() {
        return format!("{name};");
    }
    let joined: Vec<String> = args.iter().map(Arg::to_string).collect();
    format!("{name}:{};", joined.join(","))
}

/// IARU HF convention: S9 = -73 dBm, 6 dB per S-unit.
pub const S9_DBM: f64 = -73.0;

/// Return (label, fraction 0..1 of the scale S1..S9+60). e.g. -73 -> ("S9", 0.6).
pub fn dbm_to_s(dbm: f64) -> (String, f64) {
    // Python's round() is round-half-to-even.
    let (label, frac) = if dbm >= S9_DBM {
        let over = dbm - S9_DBM;
        let label = if over < 5.0 {
            "S9".to_owned()
        } else {
            format!("S9+{}", (over / 10.0).round_ties_even() as i64 * 10)
        };
        (label, 0.6 + over.min(60.0) / 60.0 * 0.4)
    } else {
        let s = (9.0 + (dbm - S9_DBM) / 6.0).max(1.0);
        (format!("S{}", s.round_ties_even() as i64), (s - 1.0) / 8.0 * 0.6)
    };
    (label, frac.clamp(0.0, 1.0))
}
