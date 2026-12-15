//! Voice Pipes -- a local, modular voice pipeline.
//!
//! Chains speech-to-text, text processing, and text-to-speech stages
//! into configurable pipelines that run entirely on-device.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a panic in the engine takes a caller's session with it"
    )
)]
#![cfg_attr(
    test,
    allow(
        clippy::unimplemented,
        clippy::panic_in_result_fn,
        clippy::get_unwrap,
        reason = "test fakes leave unused trait methods unimplemented, and a test fails by panicking"
    )
)]

pub mod agent;
pub mod api;
pub mod audio;
pub mod audit;
pub mod component;
pub mod config;
/// The inference-session pool, now its own crate so a plugin can share it.
pub use voice_pipes_onnx as onnx;
/// The plugin SDK, for a host that builds providers without depending on it
/// directly.
pub use voice_pipes_sdk as sdk;
pub mod pipeline;
pub mod plugins;
#[cfg(feature = "realtime")]
pub mod realtime;
pub mod stt;
pub mod telemetry;
pub mod text;
pub mod transport;
pub mod tts;
pub mod vad;

#[cfg(any(
    feature = "component-server",
    feature = "stt-grpc",
    feature = "tts-grpc",
    feature = "text-grpc",
    feature = "post-grpc",
))]
pub mod grpc;

pub mod commands;

#[cfg(test)]
#[path = "tests/support.rs"]
pub(crate) mod test_support;
