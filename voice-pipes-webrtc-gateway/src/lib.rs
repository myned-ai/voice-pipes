//! Opt-in WHIP/WebRTC-to-WebSocket edge media gateway for Voice Pipes.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::cast_possible_truncation
    )
)]

pub mod auth;
pub mod bridge;
pub mod config;
pub mod rtp_sync;
pub mod whip;
