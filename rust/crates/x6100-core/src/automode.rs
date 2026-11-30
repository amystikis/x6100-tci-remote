//! Which mode a frequency should be in. Port of `automode.py`. Owner: C.

use crate::panelinfo::{PlanSegment, PLAN_CW, PLAN_DIGITAL, PLAN_PHONE};

pub const LSB_BELOW_HZ: i64 = 10_000_000;
/// Modes the automatic selection may replace; AM, FM and the rest stay as they are.
pub const REPLACEABLE: [&str; 6] = ["lsb", "usb", "cw", "cwr", "digl", "digu"];

pub fn sideband(hz: i64) -> &'static str {
    if hz < LSB_BELOW_HZ {
        "lsb"
    } else {
        "usb"
    }
}

/// "lsb"/"usb"/"cw"/"digu", or `None` when there is no rule.
pub fn desired_mode(hz: i64, in_band: bool, plan: &[PlanSegment]) -> Option<&'static str> {
    if !in_band {
        return None;
    }
    // no plan for this part (or none loaded yet): treat it as voice
    let Some(seg) = plan.iter().find(|s| s.lo <= hz && hz < s.hi) else {
        return Some(sideband(hz));
    };
    match seg.kind {
        PLAN_CW => Some("cw"),
        PLAN_DIGITAL => Some("digu"),
        PLAN_PHONE => Some(sideband(hz)),
        _ => None,
    }
}

/// Python `EQUIVALENT[wanted]`: the modes that already satisfy `wanted` (each mode only itself).
pub fn equivalent(wanted: &str) -> &'static [&'static str] {
    match wanted {
        "lsb" => &["lsb"],
        "usb" => &["usb"],
        "digu" => &["digu"],
        "cw" => &["cw"],
        _ => &[],
    }
}

/// True if `current` should be replaced by `wanted` (AM, FM etc. and modes already right stay).
pub fn needs_change(current: &str, wanted: Option<&str>) -> bool {
    match wanted {
        Some(w) => REPLACEABLE.contains(&current) && !equivalent(w).contains(&current),
        None => false,
    }
}
