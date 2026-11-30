//! Port of tests/test_spectrum.py (the non-GUI parts: frame parsing, the allowlist, PanelClient against the fake
//! panel server, PanelInfo and merge_cw). The SpectrumView/Leveler tests belong to the GUI crate.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use x6100_core::fakeradio::{serve_fake_panel, FakePanel, FakeRadio, FakeServer};
use x6100_core::panelinfo::{merge_cw, InfoKind, PanelInfo};
use x6100_core::spectrum::{
    is_allowed, pack_frame, parse_frame, PanelClient, PanelError, PanelEvent, RadioKey, SpectrumFrame, DEFAULT_HOLD,
    HEADER_SIZE, KEY_NAMES,
};

#[test]
fn header_layout_matches_captured_frame() {
    // first 24 bytes of a frame captured from a real radio (firmware v0.3.9)
    let mut data = vec![
        255, 255, 0, 4, 152, 29, 109, 0, 160, 134, 1, 0, 149, 196, 110, 0, 148, 151, 152, 151, 146, 140, 149, 151,
    ];
    data.extend(std::iter::repeat_n(150u8, 1024 - 8));
    let f = parse_frame(&data).unwrap();
    assert_eq!(
        (f.center_hz, f.span_hz, f.seq, f.bins.len()),
        (7_151_000, 100_000, 7_259_285, 1024)
    );
    assert_eq!(&f.bins[..8], &[148, 151, 152, 151, 146, 140, 149, 151]);
    assert!((f.hz_per_bin() - 97.65625).abs() < 1e-9);
    assert!((f.freq_at(512.0) - 7_151_000.0).abs() < 1e-6);
}

#[test]
fn parse_rejects_other_binary_frames() {
    assert!(parse_frame(b"").is_none());
    let mut jpeg = vec![32, 3, 224, 1, 0, 0, 0, 0, 255, 216];
    jpeg.extend(vec![0u8; 50_000]);
    assert!(parse_frame(&jpeg).is_none()); // JPEG screen frame
    let good = pack_frame(14_200_000, 100_000, 1, &[0u8; 1024]);
    assert!(parse_frame(&good).is_some() && good.len() == HEADER_SIZE + 1024);
    assert!(parse_frame(&good[..good.len() - 1]).is_none()); // truncated
    assert!(parse_frame(&pack_frame(14_200_000, 0, 1, &[0u8; 16])).is_none()); // zero span
}

#[test]
fn pack_roundtrip() {
    let bins: Vec<u8> = (0..=255).collect();
    let f = parse_frame(&pack_frame(7_000_000, 50_000, 42, &bins)).unwrap();
    assert_eq!((f.center_hz, f.span_hz, f.seq), (7_000_000, 50_000, 42));
    assert_eq!(f.bins, bins);
}

#[test]
fn whitelist_never_allows_power_or_ptt() {
    let token = format!("auth {}", "ab".repeat(16));
    for ok in [
        "screen 0",
        "panel 1",
        "ping 1",
        "control take",
        "control release",
        "pair?",
        "key PRE 1",
        "key ATU 0",
        "pair 123456 my-app",
        token.as_str(),
    ] {
        assert!(is_allowed(ok), "{ok}");
    }
    for bad in [
        "key POWER 1",
        "key PTT 1",
        "key KEY 1",
        "key MFK 1",
        "key PRE 2",
        "key PRE",
        "screen 1",
        "pair 12345 x",
        "pair 123456",
        "pair ?",
        "auth zz",
        "control grab",
        "key PRE 1; key POWER 1",
        "key  PRE 1",
        "key PRE 1\n",
        "panel 1\nkey POWER 1",
        "pair 123456 x\nkey POWER 1",
    ] {
        assert!(!is_allowed(bad), "{bad:?}");
    }
    assert_eq!(KEY_NAMES, ["PRE", "AB", "VM", "FST", "ATU"]);
    assert_eq!(RadioKey::ALL.map(RadioKey::as_str), KEY_NAMES);
    // POWER/PTT cannot even be named as a key
    assert_eq!(RadioKey::from_name("POWER"), None);
    assert_eq!(RadioKey::from_name("PTT"), None);
    assert_eq!(RadioKey::from_name("ATU"), Some(RadioKey::Atu));
}

#[tokio::test]
async fn client_refuses_other_commands() {
    let c = PanelClient::new("ws://127.0.0.1:1/", None, None);
    for bad in ["key POWER", "key POWER 1", "key PTT 1"] {
        assert!(matches!(c.send_checked(bad).await, Err(PanelError::NotAllowed(t)) if t == bad));
    }
    assert!(matches!(c.pair("12", "x").await, Err(PanelError::NotAllowed(_))));
    // allowed text while disconnected: a silent no-op
    assert!(c.send_checked("ping 1").await.is_ok());
}

// ---- against the fake panel server ------------------------------------------------------------------

struct Session {
    radio: FakeRadio,
    panel: FakePanel,
    server: FakeServer,
}

async fn fake_panel() -> Session {
    let radio = FakeRadio::new(false);
    let (panel, server) = serve_fake_panel(radio.clone(), 0, "127.0.0.1").await.unwrap();
    Session { radio, panel, server }
}

#[derive(Default)]
struct Seen {
    frames: Vec<Arc<SpectrumFrame>>,
    kinds: Vec<InfoKind>,
    paired: Vec<(String, Option<String>)>,
    opened: bool,
}

fn start(client: &PanelClient) -> (Arc<Mutex<Seen>>, tokio::task::JoinHandle<Result<(), PanelError>>) {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s = Arc::clone(&seen);
    client.set_event_handler(Some(Arc::new(move |ev| {
        let mut s = s.lock().unwrap();
        match ev {
            PanelEvent::Open => s.opened = true,
            PanelEvent::Frame(f) => s.frames.push(f),
            PanelEvent::Info(k) => s.kinds.push(k),
            PanelEvent::Paired { role, key } => s.paired.push((role, key)),
        }
    })));
    let c = client.clone();
    (seen, tokio::spawn(async move { c.run().await }))
}

async fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..150 {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cond()
}

async fn stop(client: &PanelClient, task: tokio::task::JoinHandle<Result<(), PanelError>>) {
    client.close().await;
    let r = tokio::time::timeout(Duration::from_secs(5), task).await;
    assert!(
        matches!(r, Ok(Ok(Ok(())))),
        "run did not end cleanly after close: {r:?}"
    );
}

#[tokio::test]
async fn client_sends_only_whitelisted_commands_and_receives_frames() {
    let s = fake_panel().await;
    let c = PanelClient::new(s.server.url(), None, None).with_keepalive(Duration::from_millis(100));
    let (seen, task) = start(&c);
    assert!(wait_for(|| seen.lock().unwrap().frames.len() >= 5).await);
    {
        let seen = seen.lock().unwrap();
        assert!(seen.opened);
        let vfo = s.radio.snapshot().vfo[&0];
        assert_eq!(i64::from(seen.frames[0].center_hz), vfo);
        assert_eq!(seen.frames[0].span_hz, 100_000);
        let seqs: Vec<u32> = seen.frames.iter().map(|f| f.seq).collect();
        let mut sorted = seqs.clone();
        sorted.sort();
        assert_eq!(seqs, sorted);
    }
    assert!(c.frames() >= 5);
    tokio::time::sleep(Duration::from_millis(250)).await; // keepalive pings
    let log = s.panel.snapshot().log;
    assert_eq!(&log[..2], &["screen 0", "panel 1"]);
    assert!(
        log.iter().all(|m| is_allowed(m)) && log.iter().any(|m| m == "ping 1"),
        "{log:?}"
    );
    stop(&c, task).await;
    assert!(!c.is_connected());
}

#[tokio::test]
async fn spectrum_follows_fake_vfo() {
    let s = fake_panel().await;
    let c = PanelClient::new(s.server.url(), None, None);
    let (seen, task) = start(&c);
    tokio::time::sleep(Duration::from_millis(300)).await;
    s.radio.update(|st| {
        st.vfo.insert(0, 14_200_000);
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.frames.first().unwrap().center_hz, 7_151_000);
        assert_eq!(seen.frames.last().unwrap().center_hz, 14_200_000);
    }
    stop(&c, task).await;
}

#[tokio::test]
async fn client_collects_info_from_fake_panel() {
    let s = fake_panel().await;
    let c = PanelClient::new(s.server.url(), None, None);
    let (seen, task) = start(&c);
    assert!(wait_for(|| seen.lock().unwrap().kinds.contains(&InfoKind::Spots)).await);
    let kinds = seen.lock().unwrap().kinds.clone();
    for k in [
        InfoKind::Bands,
        InfoKind::Plan,
        InfoKind::State,
        InfoKind::Ft8,
        InfoKind::Cw,
        InfoKind::Spots,
    ] {
        assert!(kinds.contains(&k), "{k:?} missing from {kinds:?}");
    }
    c.with_info(|i| {
        assert!(i.hello.starts_with("OpenX6X00"), "{}", i.hello);
        assert_eq!(i.spots.len(), 5);
    });
    stop(&c, task).await;
}

async fn connected(
    url: &str,
    token: Option<&str>,
) -> (
    PanelClient,
    Arc<Mutex<Seen>>,
    tokio::task::JoinHandle<Result<(), PanelError>>,
) {
    let c = PanelClient::new(url, None, token);
    let (seen, task) = start(&c);
    let c2 = c.clone();
    wait_for(|| c2.with_info(|i| !i.hello.is_empty())).await;
    (c, seen, task)
}

#[tokio::test]
async fn unpaired_client_cannot_press_keys() {
    let s = fake_panel().await;
    let (c, _seen, task) = connected(&s.server.url(), None).await;
    assert_eq!(c.with_info(|i| i.role.clone()), "view");
    match c.press(RadioKey::Pre, DEFAULT_HOLD).await {
        Err(PanelError::ControlDenied(m)) => {
            assert_eq!(
                m,
                "This app is not paired with the radio, so it may only watch. Use Pair..."
            )
        }
        other => panic!("{other:?}"),
    }
    // pressing POWER is impossible by construction; the raw text is refused by the gate
    assert!(RadioKey::from_name("POWER").is_none());
    assert!(matches!(
        c.send_checked("key POWER 1").await,
        Err(PanelError::NotAllowed(_))
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let snap = s.panel.snapshot();
    assert!(
        !snap
            .log
            .iter()
            .any(|m| m.starts_with("key") || m.starts_with("control")),
        "{:?}",
        snap.log
    );
    assert!(snap.keys_pressed.is_empty());
    stop(&c, task).await;
}

#[tokio::test]
async fn pairing_then_key_press_changes_radio_state() {
    let s = fake_panel().await;
    let (c, seen, task) = connected(&s.server.url(), None).await;
    c.pair("123456", "x").await.unwrap(); // no code requested yet: nothing happens
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(seen.lock().unwrap().paired.is_empty() && c.with_info(|i| i.role.clone()) == "view");
    c.request_pair_code().await.unwrap(); // "pair?": the radio shows the code
    c.pair("000000", "x").await.unwrap(); // wrong code: nothing happens
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(seen.lock().unwrap().paired.is_empty() && c.with_info(|i| i.role.clone()) == "view");
    c.pair("123456", "test-app").await.unwrap();
    assert!(wait_for(|| !seen.lock().unwrap().paired.is_empty()).await);
    assert_eq!(
        seen.lock().unwrap().paired,
        vec![("operate".to_owned(), Some(FakePanel::TOKEN.to_owned()))]
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(c.with_info(|i| i.role == "operate" && i.tx_allowed && i.is_paired()));
    let before = c.with_info(|i| i.state["pre"].as_i64().unwrap());
    c.press(RadioKey::Pre, DEFAULT_HOLD).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let snap = s.panel.snapshot();
    assert_eq!(snap.keys_pressed, vec!["PRE".to_owned()]);
    assert_eq!(c.with_info(|i| i.state["pre"].as_i64().unwrap()), (before + 1) % 3);
    assert_eq!(
        &snap.log[snap.log.len() - 3..],
        &["key PRE 1", "key PRE 0", "control release"]
    );
    stop(&c, task).await;
}

#[tokio::test]
async fn cancelled_press_still_releases_the_key() {
    let s = fake_panel().await;
    let (c, _seen, task) = connected(&s.server.url(), Some(FakePanel::TOKEN)).await;
    let c2 = c.clone();
    assert!(wait_for(|| c2.with_info(|i| i.role == "operate")).await);
    // cancel while the key is held down
    let r = tokio::time::timeout(
        Duration::from_millis(300),
        c.press(RadioKey::Atu, Duration::from_secs(5)),
    )
    .await;
    assert!(r.is_err());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let log = s.panel.snapshot().log;
    assert_eq!(
        &log[log.len() - 3..],
        &["key ATU 1", "key ATU 0", "control release"],
        "{log:?}"
    );
    stop(&c, task).await;
}

#[tokio::test]
async fn close_waits_until_a_queued_control_release_is_written() {
    let s = fake_panel().await;
    let (c, _seen, task) = connected(&s.server.url(), Some(FakePanel::TOKEN)).await;
    let c2 = c.clone();
    assert!(wait_for(|| c2.with_info(|i| i.role == "operate")).await);
    c.press(RadioKey::Vm, DEFAULT_HOLD).await.unwrap(); // `control release` is only queued here
    c.close().await; // must not return before the socket task wrote it and finished
    assert!(task.is_finished(), "close returned while run was still going");
    task.abort(); // what the worker does next: must not lose anything
    tokio::time::sleep(Duration::from_millis(100)).await;
    let log = s.panel.snapshot().log;
    assert_eq!(&log[log.len() - 3..], &["key VM 1", "key VM 0", "control release"], "{log:?}");
}

#[tokio::test]
async fn saved_key_authenticates_a_new_connection() {
    let s = fake_panel().await;
    let (c, _seen, task) = connected(&s.server.url(), Some(FakePanel::TOKEN)).await;
    let c2 = c.clone();
    assert!(wait_for(|| c2.with_info(|i| i.role == "operate")).await);
    assert_eq!(s.panel.snapshot().log[0], format!("auth {}", FakePanel::TOKEN));
    stop(&c, task).await;
    // malformed key is dropped, not sent
    let (c2, _seen2, task2) = connected(&s.server.url(), Some("not-hex!")).await;
    assert!(c2.token().is_none());
    assert_eq!(c2.with_info(|i| i.role.clone()), "view");
    stop(&c2, task2).await;
}

// ---- panel info (bands, plan, spots, state, cw) -----------------------------------------------------

// lines copied from a real radio (firmware v0.3.9)
const REAL_SPOTS: &str = concat!(
    r#"spots [{"f":7043000,"c":"AC4WW","m":"CW","a":0,"s":"WB6BEE-#","k":"POTA US-9774 CW","al":0},"#,
    r#"{"f":7183000,"c":"AC1RH","m":"SSB","a":0,"s":"VA2YH","k":"POTA US-0449 SSB","al":0}]"#
);
const REAL_STATE: &str = concat!(
    r#"state {"freq":7174000,"mode":0,"flo":50,"fhi":3050,"kt":700,"agc":0,"pre":1,"att":0,"nb":0,"nr":0,"#,
    r#""sql":0,"rfg":70,"vol":0,"pwr":2.5,"step":500,"zoom":4,"vfo":0,"atu":0,"bat":-1,"tx":0,"lock":0,"#,
    r#""tune":0,"tune_s":15,"ulock":0,"cwrise":0}"#
);

#[test]
fn panelinfo_parses_real_lines() {
    let mut i = PanelInfo::default();
    assert_eq!(i.apply(REAL_SPOTS), Some(InfoKind::Spots));
    assert_eq!(i.spots.len(), 2);
    let s = &i.spots[0];
    assert_eq!(
        (
            s.freq,
            s.call.as_str(),
            s.mode.as_str(),
            s.age,
            s.spotter.as_str(),
            s.comment.as_str(),
            s.alert
        ),
        (7_043_000, "AC4WW", "CW", 0, "WB6BEE-#", "POTA US-9774 CW", false)
    );
    assert_eq!(
        s.describe(),
        "AC4WW  CW  7043.0 kHz\nPOTA US-9774 CW\nspotted by WB6BEE-#, 0 min ago"
    );
    assert_eq!(i.spots_in(7_100_000.0, 7_200_000.0)[0].call, "AC1RH");
    assert_eq!(
        i.apply("plan [[1810000,1838000,0],[1838000,1843000,1],[1843000,2000000,2]]"),
        Some(InfoKind::Plan)
    );
    let plan: Vec<(i64, i32)> = i.plan.iter().map(|p| (p.lo, p.kind)).collect();
    assert_eq!(plan, vec![(1_810_000, 0), (1_838_000, 1), (1_843_000, 2)]);
    assert_eq!(
        i.apply(r#"bands [{"n":"160m","a":1810000,"b":2000000}]"#),
        Some(InfoKind::Bands)
    );
    assert_eq!(i.bands[0].name, "160m");
    assert_eq!(i.apply(REAL_STATE), Some(InfoKind::State));
    assert_eq!(i.battery(), None);
    assert_eq!(i.cw_pitch(), 700);
    let items = i.status_items();
    let get = |label: &str| {
        items
            .iter()
            .find(|it| it.label == label)
            .map(|it| (it.value.clone(), it.highlighted))
    };
    assert_eq!(get("PRE"), Some(("1".into(), true)));
    assert_eq!(get("NB"), Some(("off".into(), false)));
    assert_eq!(get("PWR"), Some(("2.5 W".into(), true)));
    assert_eq!(get("RFG"), Some(("70".into(), true)));
    assert_eq!(get("BAT"), None); // bat -1 = unknown
    i.apply(r#"state {"bat":18}"#);
    let bat = i.status_items().into_iter().find(|it| it.label == "BAT").unwrap();
    assert!(bat.highlighted && bat.value == "18%"); // low battery highlighted
    assert_eq!(i.state["freq"], 7_174_000); // merged, not replaced
    assert_eq!(i.apply(r#"ft8 {"open":0,"tx":0}"#), Some(InfoKind::Ft8));
    assert_eq!(i.ft8["open"], 0);
}

#[test]
fn panelinfo_ignores_junk() {
    let mut i = PanelInfo::default();
    for line in [
        "m -101.5",
        "spots not-json",
        "plan [[1,2]]",
        "bands [{}]",
        "",
        "keys POWER GEN",
        "unknown 1",
    ] {
        assert_eq!(i.apply(line), None, "{line}");
    }
    assert!(i.spots.is_empty() && i.plan.is_empty() && i.bands.is_empty());
}

#[test]
fn panelinfo_role_and_ctl_lines() {
    let mut i = PanelInfo::default();
    assert_eq!(i.role, "view");
    assert_eq!(i.apply("role operate 1 -my app"), Some(InfoKind::Role));
    assert_eq!(
        (i.role.as_str(), i.tx_allowed, i.role_name.as_str()),
        ("operate", true, "my app")
    );
    assert_eq!(i.apply("role"), None);
    assert_eq!(i.role, "operate");
    assert_eq!(i.apply("ctl phone x"), Some(InfoKind::Ctl));
    assert_eq!(i.ctl_who, "phone");
    assert_eq!(i.apply("volmax 55"), Some(InfoKind::VolMax));
    assert_eq!(i.volmax, 55);
    assert_eq!(i.apply("pwrmax x"), None);
    assert_eq!(i.apply(r#"cw "CQ ""#), Some(InfoKind::Cw));
    assert_eq!(i.cw_text, "CQ ");
}

#[test]
fn merge_cw_handles_increments_and_full_buffers() {
    assert_eq!(merge_cw("", "CQ "), "CQ ");
    assert_eq!(merge_cw("CQ CQ ", "DE K1TTT "), "CQ CQ DE K1TTT "); // increments
    assert_eq!(merge_cw("CQ CQ ", "CQ CQ DE K1"), "CQ CQ DE K1"); // growing buffer
    assert_eq!(merge_cw("CQ CQ DE K1", "CQ CQ DE K1"), "CQ CQ DE K1"); // repeat
    assert!(merge_cw(&"x".repeat(5000), "abc").chars().count() <= 4000);
    assert_eq!(merge_cw("é", "éa"), "éa"); // character based, not byte based
}

#[test]
fn panelinfo_parses_tx_meter_line() {
    let mut i = PanelInfo::default();
    assert_eq!(i.apply("t 2.4 1.02 7.7"), Some(InfoKind::TxMeter));
    assert_eq!((i.tx_power, i.tx_swr, i.tx_alc), (2.4, 1.02, 7.7));
    assert_eq!(i.apply("t junk"), None);
    assert_eq!(i.tx_power, 2.4);
}
