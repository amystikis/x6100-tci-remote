//! Port of tests/test_client_fake.py: end-to-end tests of `TciClient` against the fake radio (real WebSocket, no
//! hardware), plus a few checks of the fake panel server's pairing / key behaviour.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use x6100_core::fakeradio::{serve_fake, serve_fake_panel, FakePanel, FakeRadio};
use x6100_core::tci::{TciClient, TciEvent, TxSource};

async fn until(mut cond: impl FnMut() -> bool) {
    let mut t = 0.0;
    while !cond() {
        tokio::time::sleep(Duration::from_millis(20)).await;
        t += 0.02;
        assert!(t < 3.0, "timed out");
    }
}

async fn with_radio<F, Fut>(listen_only: bool, body: F)
where
    F: FnOnce(FakeRadio, TciClient) -> Fut,
    Fut: Future<Output = ()>,
{
    let (radio, server) = serve_fake(0, listen_only, "127.0.0.1").await.expect("serve");
    let client = TciClient::new(format!("ws://127.0.0.1:{}/", server.port()));
    let task = tokio::spawn({
        let c = client.clone();
        async move { c.run().await }
    });
    until(|| client.with_state(|s| s.ready)).await;
    body(radio, client.clone()).await;
    client.close().await;
    let res = tokio::time::timeout(Duration::from_secs(3), task).await.expect("run returns after close");
    let res = res.expect("join");
    assert!(res.is_ok(), "{res:?}");
    assert!(!client.is_connected());
    drop(server);
}

#[tokio::test]
async fn init_burst_populates_state() {
    with_radio(false, |_radio, c| async move {
        let s = c.state();
        assert_eq!((s.device.as_str(), s.freq(), s.mode.as_str()), ("OpenX6X00", 7_151_000, "lsb"));
        until(|| c.with_state(|s| s.smeter_dbm > -140.0)).await;
    })
    .await;
}

#[tokio::test]
async fn tune_mode_filter_agc_roundtrip() {
    with_radio(false, |_radio, c| async move {
        c.set_freq(14_200_000, 0).await.unwrap();
        c.set_mode("usb").await.unwrap();
        c.set_filter(50, 2850).await.unwrap();
        c.set_agc("fast").await.unwrap();
        until(|| {
            c.with_state(|s| (s.freq(), s.mode.clone(), s.filter_hi, s.agc.clone()))
                == (14_200_000, "usb".to_owned(), 2850, "fast".to_owned())
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn listen_only_radio_refuses_tuning_and_keying() {
    with_radio(true, |_radio, c| async move {
        c.set_freq(14_200_000, 0).await.unwrap();
        c.set_ptt(true, false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let s = c.state();
        assert_eq!(s.freq(), 7_151_000);
        assert!(!s.trx);
    })
    .await;
}

#[tokio::test]
async fn rx_audio_stream() {
    with_radio(false, |_radio, c| async move {
        let got: Arc<Mutex<Vec<(u32, usize)>>> = Arc::default();
        let g = got.clone();
        c.set_event_handler(Some(Arc::new(move |ev| {
            if let TciEvent::Audio { header, samples } = ev {
                g.lock().unwrap().push((header.sample_rate, samples.len()));
            }
        })));
        c.start_audio().await.unwrap();
        until(|| got.lock().unwrap().len() >= 3).await;
        assert_eq!(got.lock().unwrap()[0], (48000, 2048));
        assert!(c.rx_frames() >= 3);
        c.stop_audio().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn ptt_with_radio_microphone() {
    with_radio(false, |radio, c| async move {
        c.set_ptt(true, false).await.unwrap();
        until(|| c.with_state(|s| s.trx)).await;
        c.set_ptt(false, false).await.unwrap();
        until(|| !c.with_state(|s| s.trx)).await;
        assert_eq!(radio.snapshot().tx_audio_frames, 0);
    })
    .await;
}

struct Silence;

impl TxSource for Silence {
    fn read_frames(&self, frames: usize) -> Vec<f32> {
        vec![0.0; frames * 2]
    }
}

#[tokio::test]
async fn ptt_with_tci_audio_answers_tx_chrono() {
    with_radio(false, |radio, c| async move {
        c.set_tx_source(Some(Arc::new(Silence)));
        c.set_ptt(true, true).await.unwrap();
        until(|| radio.snapshot().tx_audio_frames >= 2).await;
        assert!(radio.snapshot().keyed_with_tci);
        assert!(c.tx_frames() >= 2);
        c.set_ptt(false, false).await.unwrap();
        until(|| !c.with_state(|s| s.trx)).await;
    })
    .await;
}

#[tokio::test]
async fn sends_while_disconnected_are_silent_noops() {
    let c = TciClient::new("ws://127.0.0.1:9/");
    assert!(!c.is_connected());
    c.set_ptt(false, false).await.unwrap();
    c.close().await;
}

#[tokio::test]
async fn fake_radio_logs_commands_and_broadcasts() {
    let radio = FakeRadio::new(false);
    let cmd = x6100_core::tci::parse_commands("trx:0,true,tci;").remove(0);
    assert_eq!(radio.handle_command(&cmd), vec![("trx:0,true;".to_owned(), true)]);
    let s = radio.snapshot();
    assert!(s.trx && s.keyed_with_tci);
    assert_eq!(s.log, vec!["trx:0,true,tci;".to_owned()]);
    assert_eq!(radio.init_burst().last().map(String::as_str), Some("ready;"));
}

// fake panel server -------------------------------------------------------------------------------------

async fn next_text<S>(ws: &mut S, prefix: &str) -> String
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let fut = async {
        loop {
            if let Some(Ok(Message::Text(t))) = ws.next().await {
                if t.as_str().starts_with(prefix) {
                    return t.as_str().to_owned();
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(3), fut).await.expect("timed out waiting for panel line")
}

#[tokio::test]
async fn fake_panel_pairing_control_and_keys() {
    let radio = FakeRadio::new(false);
    let (panel, server) = serve_fake_panel(radio, 0, "127.0.0.1").await.unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(server.url()).await.unwrap();
    assert_eq!(next_text(&mut ws, "hello").await, "hello OpenX6X00 - fake");
    assert!(next_text(&mut ws, "state ").await.contains("\"freq\":7151000"));

    // a key press without pairing and control is ignored
    ws.send(Message::text("key PRE 1")).await.unwrap();
    // the code must be requested (shown on the radio) before pairing works
    ws.send(Message::text("pair 123456 laptop")).await.unwrap();
    ws.send(Message::text("pair?")).await.unwrap();
    ws.send(Message::text("pair 123456 my laptop")).await.unwrap();
    assert_eq!(next_text(&mut ws, "paired").await, format!("paired operate {}", FakePanel::TOKEN));
    assert_eq!(next_text(&mut ws, "role").await, "role operate 1 my laptop");
    ws.send(Message::text("control take")).await.unwrap();
    assert_eq!(next_text(&mut ws, "ctl").await, "ctl me 1");
    ws.send(Message::text("key ATU 1")).await.unwrap();
    assert!(next_text(&mut ws, "state ").await.contains("\"atu\":0"));
    ws.send(Message::text("key ATU 0")).await.unwrap();
    ws.send(Message::text("control release")).await.unwrap();
    assert_eq!(next_text(&mut ws, "ctl").await, "ctl none 0");

    let s = panel.snapshot();
    assert_eq!(s.keys_pressed, vec!["ATU".to_owned()]);
    assert!(s.code_shown);
    assert_eq!(s.log.first().map(String::as_str), Some("key PRE 1"));
}

#[tokio::test]
async fn fake_panel_auth_with_token() {
    let radio = FakeRadio::new(false);
    let (_panel, server) = serve_fake_panel(radio, 0, "127.0.0.1").await.unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(server.url()).await.unwrap();
    ws.send(Message::text(format!("auth {}", FakePanel::TOKEN))).await.unwrap();
    assert_eq!(next_text(&mut ws, "role operate").await, "role operate 1 tester");
}

#[test]
fn fake_panel_spectrum_has_cw_carrier_above_pitch() {
    let panel = FakePanel::new(FakeRadio::new(false));
    let bins = panel.spectrum_bins(7_151_000);
    assert_eq!(bins.len(), FakePanel::NBINS);
    // the carrier at VFO + 770 Hz (bin 512 + 770/97.65 ~ 519.9) stands well above the ~142 noise floor
    let hz_per_bin = f64::from(FakePanel::SPAN) / FakePanel::NBINS as f64;
    let idx = (512.0 + 770.0 / hz_per_bin).round() as usize;
    assert!(bins[idx] > 160, "bin {idx} = {}", bins[idx]);
}
