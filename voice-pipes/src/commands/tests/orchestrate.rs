use super::*;
use crate::api::types::SessionPersistenceConfig;

fn cfg(provider: SessionStoreProvider) -> SessionPersistenceConfig {
    SessionPersistenceConfig {
        provider,
        path: None,
    }
}

#[test]
fn memory_provider_is_accepted() {
    assert!(build_session_store(&cfg(SessionStoreProvider::Memory), 100).is_ok());
}

/// A build without the `SQLite` store says so; it does not hand back a
/// store that forgets everything on restart.
#[cfg(not(feature = "session-sqlite"))]
#[test]
fn sqlite_without_the_feature_is_refused() {
    let Err(error) = build_session_store(&cfg(SessionStoreProvider::Sqlite), 100) else {
        panic!("a build without session-sqlite accepted the sqlite provider");
    };
    assert!(error.to_string().contains("session-sqlite"), "{error}");
}
