//! `fakeradio --port 50001 [--listen-only] [--panel-port 50002|-1]`. Owner: B.

use clap::Parser;
use x6100_core::fakeradio::{run_cli, FakeArgs};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt::init();
    run_cli(FakeArgs::parse()).await
}
