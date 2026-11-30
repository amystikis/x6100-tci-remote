//! TCI (Transceiver Control Interface) client library: wire format, state model, binary streams, client.

pub mod client;
pub mod protocol;
pub mod state;
pub mod stream;

pub use client::{ClientError, TciClient, TciEvent, TciEventHandler, TxSource};
pub use protocol::{dbm_to_s, format_command, parse_commands, Arg, Command};
pub use state::{RadioState, StateField};
pub use stream::{
    decode_stream, encode_tx_audio, StreamError, StreamHeader, FORMAT_FLOAT32, STREAM_IQ, STREAM_RX_AUDIO,
    STREAM_TX_AUDIO, STREAM_TX_CHRONO,
};
