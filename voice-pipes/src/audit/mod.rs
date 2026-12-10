//! Audit trail -- records pipeline events for offline inspection.

pub mod events;
pub mod retention;
pub mod session_audio;
pub mod sink;
pub mod store;
pub mod streaming;
pub mod tap;

pub use events::TraceEvent;
pub use session_audio::{SessionRecorder, Side as SessionAudioSide};
pub use sink::{AuditRecord, AuditSink};
pub use store::{
    AuditStore, InMemorySessionStore, LocalFsAuditStore, SessionFilter, SessionStore, StoredBlob,
    TurnFilter,
};
pub use streaming::{AuditEvent, StreamingAuditSink};
pub use tap::{AuditTap, TapSide};

#[cfg(test)]
#[path = "tests/test_support.rs"]
pub(crate) mod test_support;
