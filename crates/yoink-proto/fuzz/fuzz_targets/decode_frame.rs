//! Feeds arbitrary bytes to every frame and payload decoder. No input may
//! panic, and any message that decodes must re-encode.
//!
//! Run from `crates/yoink-proto`: `cargo +nightly fuzz run decode_frame`.
#![no_main]

use libfuzzer_sys::fuzz_target;
use yoink_proto::{
    decode_control_frame, decode_control_payload, decode_input_frame, decode_input_payload,
    decode_motion, decode_pair_frame, decode_pair_payload, encode_control, encode_input,
    encode_motion, encode_pair,
};

fuzz_target!(|data: &[u8]| {
    if let Ok((msg, _)) = decode_control_frame(data) {
        assert!(encode_control(&msg).is_ok());
    }
    if let Ok(msg) = decode_control_payload(data) {
        assert!(encode_control(&msg).is_ok());
    }
    if let Ok((msg, _)) = decode_pair_frame(data) {
        assert!(encode_pair(&msg).is_ok());
    }
    if let Ok(msg) = decode_pair_payload(data) {
        assert!(encode_pair(&msg).is_ok());
    }
    if let Ok((msg, _)) = decode_input_frame(data) {
        assert!(encode_input(&msg).is_ok());
    }
    if let Ok(msg) = decode_input_payload(data) {
        assert!(encode_input(&msg).is_ok());
    }
    if let Ok(motion) = decode_motion(data) {
        assert!(encode_motion(&motion).is_ok());
    }
});
