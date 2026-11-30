//! Headless end-to-end smoke test: spawn the real `fakeradio` binary on ephemeral ports, then drive it with the
//! core `TciClient` (tune, key, unkey, close) and `PanelClient` (spectrum frames, band/spot text) over real sockets.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use x6100_core::spectrum::{PanelClient, PanelEvent};
use x6100_core::tci::protocol::Arg;
use x6100_core::tci::TciClient;

/// Kills the child process even if an assertion fails.
struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn until(mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(tokio::time::Instant::now() < deadline, "timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Last `ws://...` URL on a line printed by the binary.
fn url_in(line: &str) -> Option<String> {
    let start = line.find("ws://")?;
    Some(line[start..].split_whitespace().next()?.to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fakeradio_binary_smoke() {
    let child = Command::new(env!("CARGO_BIN_EXE_fakeradio"))
        .args(["--port", "0", "--panel-port", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn fakeradio");
    let mut child = Kill(child);
    let stdout = child.0.stdout.take().expect("stdout");
    let (tci_url, panel_url) = tokio::task::spawn_blocking(move || {
        let mut lines = BufReader::new(stdout).lines();
        let tci = lines.next().expect("tci line").expect("read");
        let panel = lines.next().expect("panel line").expect("read");
        (url_in(&tci).expect("tci url"), url_in(&panel).expect("panel url"))
    })
    .await
    .expect("join");

    // --- TCI ---
    let tci = TciClient::new(tci_url);
    let tci_task = tokio::spawn({
        let c = tci.clone();
        async move { c.run().await }
    });
    until(|| tci.with_state(|s| s.ready)).await;
    assert_eq!(tci.state().device, "OpenX6X00");
    tci.set_freq(14_074_000, 0).await.unwrap();
    tci.set_mode("usb").await.unwrap();
    until(|| tci.with_state(|s| s.freq() == 14_074_000 && s.mode == "usb")).await;
    tci.set_ptt(true, false).await.unwrap();
    until(|| tci.with_state(|s| s.trx)).await;
    // what the worker does on disconnect: unkey first, then close
    tci.send("trx", &[Arg::from(0), Arg::from(false)]).await.unwrap();
    until(|| tci.with_state(|s| !s.trx)).await;

    // --- panel ---
    let panel = PanelClient::new(panel_url, None, None);
    let frames = Arc::new(AtomicU64::new(0));
    panel.set_event_handler(Some(Arc::new({
        let frames = frames.clone();
        move |ev| {
            if let PanelEvent::Frame(f) = ev {
                assert!(!f.bins.is_empty());
                frames.fetch_add(1, Ordering::Relaxed);
            }
        }
    })));
    let panel_task = tokio::spawn({
        let p = panel.clone();
        async move { p.run().await }
    });
    until(|| frames.load(Ordering::Relaxed) >= 3).await;
    until(|| panel.with_info(|i| !i.bands.is_empty() && !i.spots.is_empty())).await;
    // the allowlist is enforced on the client: nothing outside it reaches the socket
    assert!(panel.send_checked("key POWER 1").await.is_err());
    assert!(panel.send_checked("key PTT 1").await.is_err());

    panel.close().await;
    tci.close().await;
    let r = tokio::time::timeout(Duration::from_secs(5), tci_task).await.expect("tci run ends").expect("join");
    assert!(r.is_ok(), "{r:?}");
    let r = tokio::time::timeout(Duration::from_secs(5), panel_task).await.expect("panel run ends").expect("join");
    assert!(r.is_ok(), "{r:?}");
}
