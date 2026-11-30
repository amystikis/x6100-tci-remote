//! Port of tests/test_automode.py. Owner: C.

use x6100_core::automode::{desired_mode, needs_change, sideband};
use x6100_core::panelinfo::PlanSegment;

fn plan() -> Vec<PlanSegment> {
    vec![
        PlanSegment::new(7_000_000, 7_040_000, 0),
        PlanSegment::new(7_040_000, 7_060_000, 1),
        PlanSegment::new(7_060_000, 7_200_000, 2),
        PlanSegment::new(7_200_000, 7_300_000, 3),
        PlanSegment::new(14_070_000, 14_099_000, 1),
        PlanSegment::new(14_100_000, 14_350_000, 2),
    ]
}

#[test]
fn sideband_by_band() {
    for hz in [1_840_000, 3_700_000, 5_357_000, 7_100_000] {
        assert_eq!(sideband(hz), "lsb");
    }
    for hz in [10_130_000, 14_200_000, 21_250_000, 28_400_000, 50_150_000] {
        assert_eq!(sideband(hz), "usb");
    }
}

#[test]
fn segments_decide_digital_and_cw() {
    let p = plan();
    assert_eq!(desired_mode(7_020_000, true, &p), Some("cw"));
    assert_eq!(desired_mode(7_050_000, true, &p), Some("digu")); // digital is always DIGU, even on 40 m
    assert_eq!(desired_mode(7_100_000, true, &p), Some("lsb"));
    assert_eq!(desired_mode(14_074_000, true, &p), Some("digu"));
    assert_eq!(desired_mode(14_200_000, true, &p), Some("usb"));
    assert_eq!(desired_mode(7_250_000, true, &p), None); // "other" segment: no rule
}

#[test]
fn no_rule_outside_bands_and_a_default_without_plan() {
    let p = plan();
    assert_eq!(desired_mode(9_000_000, false, &p), None);
    assert_eq!(desired_mode(3_700_000, true, &[]), Some("lsb"));
    assert_eq!(desired_mode(18_130_000, true, &p), Some("usb")); // band without plan entries: voice sideband
}

#[test]
fn needs_change_keeps_equivalent_and_deliberate_modes() {
    assert!(needs_change("usb", Some("lsb")) && needs_change("lsb", Some("cw")) && needs_change("cwr", Some("cw")));
    assert!(
        needs_change("usb", Some("digu")) && needs_change("lsb", Some("digu")) && !needs_change("digu", Some("digu"))
    );
    assert!(needs_change("digu", Some("usb")) && !needs_change("lsb", Some("lsb")));
    assert!(!needs_change("am", Some("lsb")) && !needs_change("nfm", Some("cw")) && !needs_change("lsb", None));
}
