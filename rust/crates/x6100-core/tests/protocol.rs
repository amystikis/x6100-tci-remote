//! Port of tests/test_protocol.py.

use x6100_core::tci::stream::{decode_samples, FORMAT_INT16, FORMAT_INT24};
use x6100_core::tci::{
    dbm_to_s, decode_stream, encode_tx_audio, format_command, parse_commands, Arg, Command, RadioState, StateField,
    StreamError, StreamHeader,
};
use x6100_core::tci_args;

fn allclose(a: &[f32], b: &[f32]) -> bool {
    // numpy.allclose defaults: rtol 1e-5, atol 1e-8
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() <= 1e-8 + 1e-5 * y.abs())
}

#[test]
fn parse_multiple_commands_in_one_frame() {
    let cmds = parse_commands("vfo:0,0,7151000;modulation:0,lsb;start;ready;");
    let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["vfo", "modulation", "start", "ready"]);
    assert_eq!(cmds[0].args, ["0", "0", "7151000"]);
    assert!(cmds[2].args.is_empty());
}

#[test]
fn format_command_booleans_and_numbers() {
    assert_eq!(format_command("trx", &tci_args![0, true, "tci"]), "trx:0,true,tci;");
    assert_eq!(format_command("vfo", &tci_args![0, 0, 7151000]), "vfo:0,0,7151000;");
    assert_eq!(format_command("audio_start", &tci_args![0]), "audio_start:0;");
    assert_eq!(format_command("ready", &[]), "ready;");
}

#[test]
fn state_applies_real_radio_init_burst() {
    let mut st = RadioState::default();
    let burst = "protocol:ExpertSDR3,1.9;device:OpenX6X00;vfo_limits:100000,55000000;if_limits:-48000,48000;\
                 modulations_list:lsb,usb,digl,digu,cw,cwr,am,nfm;vfo:0,0,7151000;modulation:0,lsb;\
                 rx_filter_band:0,-3050,-50;agc_mode:0,off;drive:0,24;trx:0,false;start;ready;rx_smeter:0,0,-92;";
    for c in parse_commands(burst) {
        st.apply(&c);
    }
    assert_eq!(
        (st.device.as_str(), st.freq(), st.mode.as_str(), st.filter_lo, st.filter_hi),
        ("OpenX6X00", 7151000, "lsb", -3050, -50)
    );
    assert_eq!(st.if_limits, (-48000, 48000));
    assert!(st.modulations.iter().any(|m| m == "nfm"));
    assert_eq!(st.drive, 24);
    assert!(!st.trx);
    assert!(st.ready);
    assert_eq!(st.smeter_dbm, -92.0);
}

#[test]
fn state_ignores_other_receivers_and_unknown() {
    let mut st = RadioState::default();
    assert_eq!(st.apply(&Command::new("vfo", ["1", "0", "14200000"])), None);
    assert_eq!(st.freq(), 0);
    assert_eq!(st.apply(&Command::new("something_new", ["1"])), None);
}

#[test]
fn dbm_to_s_labels() {
    for (dbm, label) in [(-110.0, "S3"), (-73.0, "S9"), (-60.0, "S9+10"), (-13.0, "S9+60")] {
        assert_eq!(dbm_to_s(dbm).0, label, "dbm {dbm}");
    }
}

#[test]
fn stream_header_roundtrip_is_64_bytes_little_endian() {
    let h = StreamHeader {
        receiver: 0,
        sample_rate: 48000,
        format: 3,
        codec: 0,
        crc: 0,
        length: 2048,
        stream_type: 1,
    };
    let raw = h.pack();
    assert_eq!(raw.len(), 64);
    assert_eq!(&raw[..4], b"\x00\x00\x00\x00");
    assert_eq!(raw[4..8], 48000u32.to_le_bytes());
    assert_eq!(StreamHeader::unpack(&raw), Ok(h));
}

#[test]
fn tx_audio_encode_decode() {
    // np.linspace(-1, 1, 16).reshape(8, 2), interleaved
    let x: Vec<f32> = (0..16).map(|i| -1.0 + 2.0 * i as f32 / 15.0).collect();
    let (hdr, s) = decode_stream(&encode_tx_audio(&x, 48000, 0)).unwrap();
    assert_eq!(hdr.stream_type, 2);
    assert_eq!(hdr.length, 16);
    assert!(allclose(&s, &x));
}

#[test]
fn sample_formats() {
    let i16b: Vec<u8> = [0i16, 16384, -32768].iter().flat_map(|v| v.to_le_bytes()).collect();
    assert!(allclose(&decode_samples(FORMAT_INT16, &i16b, 3).unwrap(), &[0.0, 0.5, -1.0]));
    let i24b: Vec<u8> = [0i32, 4194304, -8388608].iter().flat_map(|v| v.to_le_bytes()[..3].to_vec()).collect();
    assert!(allclose(&decode_samples(FORMAT_INT24, &i24b, 3).unwrap(), &[0.0, 0.5, -1.0]));
    assert_eq!(decode_samples(9, b"", 0), Err(StreamError::UnsupportedFormat(9)));
}

// ---- extra checks for behaviour the Python got from its runtime -------------------------------------------

#[test]
fn float_args_format_like_percent_g() {
    let cases = [
        (0.0, "0"),
        (1.0, "1"),
        (0.5, "0.5"),
        (-2.25, "-2.25"),
        (123456.0, "123456"),
        (1234567.0, "1.23457e+06"),
        (0.0001, "0.0001"),
        (0.00001, "1e-05"),
        (1e100, "1e+100"),
        (1.23456789, "1.23457"),
        (999999.5, "1e+06"),
    ];
    for (v, s) in cases {
        assert_eq!(Arg::Float(v).to_string(), s, "{v}");
    }
    assert_eq!(format_command("drive", &tci_args![0, 24.5]), "drive:0,24.5;");
}

#[test]
fn command_accessors_and_display() {
    let c = parse_commands(" VFO : 0 , 0 , 7151000.7 ;")[0].clone();
    assert_eq!(c.name, "vfo");
    assert_eq!(c.int(2, 0), 7151000);
    assert_eq!(c.int(9, -1), -1);
    assert_eq!(Command::new("x", ["abc"]).int(0, 5), 5);
    assert_eq!(Command::new("x", ["-3.9"]).int(0, 0), -3);
    assert!(Command::new("x", [" TRUE "]).bool(0, false));
    assert!(Command::new("x", Vec::<String>::new()).bool(0, true));
    assert_eq!(c.to_string(), "vfo:0,0,7151000.7;");
    assert_eq!(Command::new("start", Vec::<String>::new()).to_string(), "start;");
    // "name:" keeps one empty argument, like Python's "".split(",")
    assert_eq!(parse_commands("start:;")[0].args, [""]);
}

#[test]
fn state_field_names_match_python() {
    let mut st = RadioState::default();
    let f = |st: &mut RadioState, s: &str| st.apply(&parse_commands(s)[0]).map(StateField::as_str);
    assert_eq!(f(&mut st, "rx_smeter:0,0,-80;"), Some("smeter"));
    assert_eq!(f(&mut st, "modulation:0,USB;"), Some("mode"));
    assert_eq!(st.mode, "usb");
    assert_eq!(f(&mut st, "split_enable:0,true;"), Some("split_enable"));
    assert_eq!(f(&mut st, "drive:50;"), Some("drive"));
    assert_eq!(st.drive, 50);
    assert_eq!(f(&mut st, "tx_sensors:0,-10,2.5,1.1;"), Some("tx_sensors"));
    assert_eq!(st.tx_sensors, [-10.0, 2.5, 1.1]);
    assert_eq!(f(&mut st, "rx_smeter:0,0,junk;"), Some("smeter"));
    assert_eq!(st.smeter_dbm, -80.0);
}

#[test]
fn dbm_to_s_fractions_and_bounds() {
    assert_eq!(dbm_to_s(-73.0), ("S9".to_owned(), 0.6));
    assert_eq!(dbm_to_s(-200.0), ("S1".to_owned(), 0.0));
    assert_eq!(dbm_to_s(0.0).1, 1.0);
    // Python round() is half-to-even: over=25 -> round(2.5)=2 -> S9+20
    assert_eq!(dbm_to_s(-48.0).0, "S9+20");
}

#[test]
fn short_frames_are_errors() {
    assert_eq!(StreamHeader::unpack(&[0u8; 63]), Err(StreamError::ShortHeader));
    let mut frame = encode_tx_audio(&[0.1, 0.2], 48000, 0);
    frame.truncate(frame.len() - 1);
    assert_eq!(decode_stream(&frame), Err(StreamError::ShortPayload));
}
