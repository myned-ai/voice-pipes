//! Binary entrypoint for `voice-pipes-webrtc-gateway`.

#![forbid(unsafe_code)]

use clap::Parser;
use tracing::info;
use tracing_subscriber::EnvFilter;
use voice_pipes_webrtc_gateway::config::GatewayConfig;
use voice_pipes_webrtc_gateway::whip::{GatewayState, router};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,str0m=warn")),
        )
        .init();

    // Install str0m's pure-Rust crypto provider before any Rtc instance is built.
    str0m::crypto::from_feature_flags().install_process_default();

    let cfg = GatewayConfig::parse();
    if cfg.auth_required
        && cfg
            .client_token
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        && cfg
            .client_jwt_secret
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
    {
        anyhow::bail!(
            "VP_WEBRTC_AUTH_REQUIRED=true but neither VP_CLIENT_TOKEN nor VP_CLIENT_JWT_SECRET is set"
        );
    }

    let bind = cfg.bind;
    let upstream_ws = cfg.upstream_ws.clone();
    let state = GatewayState::new(cfg);
    let shutdown = state.shutdown.clone();
    let app = router(state);

    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!(%bind, %upstream_ws, "voice-pipes WebRTC edge gateway listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            info!("shutdown signal received; closing WebRTC sessions");
            shutdown.cancel();
        })
        .await?;

    Ok(())
}
