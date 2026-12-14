//! How a session ended: what both runners return to `run_session`.
//!
//! A session either ran to an ending ([`SessionEnd`]) or could not be set up
//! or kept going ([`SessionError`]). The caller matches on the type; nothing
//! reads an error's text to find out which it was.

/// Why a session's loop stopped. Every one of these is an orderly ending:
/// the client was told the totals and that the session is closing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionEnd {
    /// The handshake did not complete, so no session was ever created.
    NoHandshake,
    /// The client closed the connection.
    ClientClosed,
    /// The worker is shutting down.
    WorkerShutdown,
    /// One of the session's own tasks stopped (recogniser, synthesis, agent
    /// link): the channel it fed the loop through closed.
    PipelineClosed,
    #[cfg(feature = "realtime")]
    /// The speech-to-speech provider ended its side and was not reconnected.
    ProviderClosed,
}

impl SessionEnd {
    /// A stable name for logs and records.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NoHandshake => "no_handshake",
            Self::ClientClosed => "client_closed",
            Self::WorkerShutdown => "worker_shutdown",
            Self::PipelineClosed => "pipeline_closed",
            #[cfg(feature = "realtime")]
            Self::ProviderClosed => "provider_closed",
        }
    }
}

/// Why a session could not be set up, or could not go on.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    /// The session mode needs a provider the worker does not have.
    #[error("session mode \"{mode}\" requires {needs}")]
    MissingProvider {
        /// The negotiated mode, as on the wire.
        mode: &'static str,
        /// What is missing, as a phrase ("a TTS provider").
        needs: &'static str,
    },
    /// The audio pipeline could not be built.
    #[error("audio pipeline setup failed: {0}")]
    Setup(#[source] anyhow::Error),
    /// The task that holds the client's frames during setup panicked.
    #[error("setup drain task panicked: {0}")]
    SetupDrainPanicked(String),
    #[cfg(feature = "realtime")]
    /// The realtime runner was reached without a `[realtime_provider]`.
    #[error("realtime runner reached without [realtime_provider] config")]
    RealtimeNotConfigured,
    #[cfg(feature = "realtime")]
    /// The provider's protocol could not be built from the config.
    #[error("realtime protocol could not be built: {0}")]
    ProtocolBuild(#[source] anyhow::Error),
    #[cfg(feature = "realtime")]
    /// The provider could not be reached.
    #[error("realtime provider could not be reached: {0}")]
    ProviderConnect(#[source] anyhow::Error),
    #[cfg(feature = "realtime")]
    /// The provider refused the session's configuration.
    #[error("realtime provider refused the session config: {0}")]
    ProviderConfigure(#[source] anyhow::Error),
    #[cfg(feature = "realtime")]
    /// The provider connection failed during the session.
    #[error("realtime provider failed mid-session: {0}")]
    Provider(#[source] anyhow::Error),
}

impl SessionError {
    /// A stable name for logs and records.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::MissingProvider { .. } => "missing_provider",
            Self::Setup(_) => "setup",
            Self::SetupDrainPanicked(_) => "setup_drain_panicked",
            #[cfg(feature = "realtime")]
            Self::RealtimeNotConfigured => "realtime_not_configured",
            #[cfg(feature = "realtime")]
            Self::ProtocolBuild(_) => "protocol_build",
            #[cfg(feature = "realtime")]
            Self::ProviderConnect(_) => "provider_connect",
            #[cfg(feature = "realtime")]
            Self::ProviderConfigure(_) => "provider_configure",
            #[cfg(feature = "realtime")]
            Self::Provider(_) => "provider",
        }
    }
}

/// A session that ran to an ending.
#[derive(Debug)]
pub(crate) struct Completed {
    /// Why the loop stopped.
    pub(crate) end: SessionEnd,
    /// The client's tags, for the final session record.
    pub(crate) tags: Vec<String>,
}

/// What a runner hands back: the session's id once the handshake produced
/// one, and how the session ended.
#[derive(Debug)]
pub(crate) struct SessionOutcome {
    /// `None` when the handshake never created a session.
    pub(crate) session_id: Option<String>,
    /// The ending.
    pub(crate) result: Result<Completed, SessionError>,
}

impl SessionOutcome {
    /// The handshake did not complete.
    pub(crate) fn no_handshake() -> Self {
        Self {
            session_id: None,
            result: Ok(Completed {
                end: SessionEnd::NoHandshake,
                tags: Vec::new(),
            }),
        }
    }

    /// The session ran and ended in order.
    pub(crate) fn ended(session_id: String, end: SessionEnd, tags: Vec<String>) -> Self {
        Self {
            session_id: Some(session_id),
            result: Ok(Completed { end, tags }),
        }
    }

    /// [`failed`](Self::failed) as the `Err` a setup step returns.
    pub(crate) fn fail<T>(session_id: String, error: SessionError) -> Result<T, Self> {
        Err(Self::failed(session_id, error))
    }

    /// The session failed after the handshake.
    pub(crate) fn failed(session_id: String, error: SessionError) -> Self {
        Self {
            session_id: Some(session_id),
            result: Err(error),
        }
    }
}
