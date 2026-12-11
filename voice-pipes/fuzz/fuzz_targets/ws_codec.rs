//! Feeds arbitrary WebSocket frames to the client-message decoder.
//!
//! The first byte picks the frame kind, the rest is the frame. The decoder
//! may refuse anything; it must not panic, hang or over-allocate.
#![no_main]
#![forbid(unsafe_code)]

use axum::extract::ws::Message;
use libfuzzer_sys::fuzz_target;
use voice_pipes::transport::ws::decode_client_message;

fuzz_target!(|data: &[u8]| {
    let Some((kind, frame)) = data.split_first() else {
        return;
    };
    let message = if kind & 1 == 0 {
        Message::Binary(frame.to_vec().into())
    } else {
        Message::Text(String::from_utf8_lossy(frame).into_owned().into())
    };
    let _ = decode_client_message(message);
});
