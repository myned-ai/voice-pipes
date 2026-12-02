//! Configuration and SSRF-safe upstream target validation for the WebRTC
//! Edge Gateway.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use clap::Parser;
use url::Url;

/// Maximum accepted SDP offer body size (64 KiB).
pub const MAX_SDP_BYTES: usize = 64 * 1024;

/// Maximum accepted WebRTC `DataChannel` / WebSocket message size (1 MiB).
pub const MAX_DATA_MESSAGE_BYTES: usize = 1024 * 1024;

/// Maximum queued outbound 20 ms Opus RTP packets per session (~10 s cap).
pub const MAX_OUTBOUND_OPUS_PACKETS: usize = 500;

/// Default session idle / ICE disconnect timeout.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// CLI arguments and environment configuration for `voice-pipes-webrtc-gateway`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "voice-pipes-webrtc-gateway",
    about = "Opt-in WHIP/WebRTC-to-WebSocket edge gateway for Voice Pipes"
)]
pub struct GatewayConfig {
    /// HTTP signaling bind address (`POST /whip`, `DELETE /whip/session/{id}`, `/healthz`).
    #[arg(long, env = "VP_WEBRTC_BIND", default_value = "0.0.0.0:8815")]
    pub bind: SocketAddr,

    /// Local UDP IP address to bind per-session ICE sockets on.
    #[arg(long, env = "VP_WEBRTC_UDP_IP", default_value = "0.0.0.0")]
    pub udp_ip: IpAddr,

    /// Optional inclusive start of the UDP port range for ICE/DTLS-SRTP sockets.
    /// Leave at `0` (with `udp_port_max = 0`) to let the OS assign ephemeral ports.
    #[arg(long, env = "VP_WEBRTC_UDP_PORT_MIN", default_value_t = 0)]
    pub udp_port_min: u16,

    /// Optional inclusive end of the UDP port range for ICE/DTLS-SRTP sockets.
    #[arg(long, env = "VP_WEBRTC_UDP_PORT_MAX", default_value_t = 0)]
    pub udp_port_max: u16,

    /// Public/advertised IP address placed in ICE host candidates.
    /// Defaults to `127.0.0.1` for local development.
    #[arg(long, env = "VP_WEBRTC_PUBLIC_IP", default_value = "127.0.0.1")]
    pub public_ip: IpAddr,

    /// Default upstream `voice-pipes` worker WebSocket URL (e.g. `ws://127.0.0.1:8800/ws`).
    #[arg(
        long,
        env = "VP_WEBRTC_UPSTREAM_WS",
        default_value = "ws://127.0.0.1:8800/ws"
    )]
    pub upstream_ws: String,

    /// Comma-separated allowlist of upstream `host[:port]` targets permitted
    /// when a caller supplies `?upstream=` or `?worker_id=` override.
    /// Empty means only `upstream_ws`'s host is allowed (strict SSRF default).
    #[arg(long, env = "VP_WEBRTC_ALLOWED_UPSTREAMS", value_delimiter = ',')]
    pub allowed_upstreams: Vec<String>,

    /// Comma-separated STUN server URLs advertised via RFC 9725 `Link` headers
    /// (e.g. `stun:stun.l.google.com:19302`).
    #[arg(long, env = "VP_WEBRTC_STUN_URLS", value_delimiter = ',')]
    pub stun_urls: Vec<String>,

    /// Optional TURN server URL advertised via `Link` header.
    #[arg(long, env = "VP_WEBRTC_TURN_URL")]
    pub turn_url: Option<String>,

    /// Optional TURN username.
    #[arg(long, env = "VP_WEBRTC_TURN_USERNAME")]
    pub turn_username: Option<String>,

    /// Optional TURN credential.
    #[arg(long, env = "VP_WEBRTC_TURN_CREDENTIAL")]
    pub turn_credential: Option<String>,

    /// Maximum concurrent WebRTC sessions on this gateway instance.
    #[arg(long, env = "VP_WEBRTC_MAX_SESSIONS", default_value_t = 256)]
    pub max_sessions: usize,

    /// Comma-separated CORS allowed origins (`*` allows all).
    #[arg(long, env = "VP_WEBRTC_CORS_ORIGINS", value_delimiter = ',')]
    pub cors_origins: Vec<String>,

    /// Static client bearer token (`VP_CLIENT_TOKEN`). When set (or when
    /// `VP_CLIENT_JWT_SECRET` is set), `POST /whip` requires authentication.
    #[arg(long, env = "VP_CLIENT_TOKEN")]
    pub client_token: Option<String>,

    /// HS256 signing secret for verifying Ephemeral Client JWTs (`VP_CLIENT_JWT_SECRET`).
    #[arg(long, env = "VP_CLIENT_JWT_SECRET")]
    pub client_jwt_secret: Option<String>,

    /// Optional expected `iss` claim on Ephemeral Client JWTs.
    #[arg(long, env = "VP_JWT_ISSUER")]
    pub jwt_issuer: Option<String>,

    /// Fail-closed mode: refuse to start if neither `VP_CLIENT_TOKEN` nor
    /// `VP_CLIENT_JWT_SECRET` is set.
    #[arg(long, env = "VP_WEBRTC_AUTH_REQUIRED", default_value_t = false)]
    pub auth_required: bool,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8815),
            udp_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            udp_port_min: 0,
            udp_port_max: 0,
            public_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            upstream_ws: "ws://127.0.0.1:8800/ws".to_string(),
            allowed_upstreams: Vec::new(),
            stun_urls: Vec::new(),
            turn_url: None,
            turn_username: None,
            turn_credential: None,
            max_sessions: 256,
            cors_origins: Vec::new(),
            client_token: None,
            client_jwt_secret: None,
            jwt_issuer: None,
            auth_required: false,
        }
    }
}

/// Validate and resolve the upstream worker WebSocket URL for a WHIP request,
/// enforcing SSRF allowlisting so untrusted clients cannot point the gateway
/// at arbitrary internal metadata or LAN endpoints.
pub fn resolve_upstream_ws(
    cfg: &GatewayConfig,
    requested_override: Option<&str>,
) -> Result<Url, String> {
    let raw = requested_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.upstream_ws);

    let parsed = Url::parse(raw).map_err(|e| format!("invalid upstream WebSocket URL: {e}"))?;
    if !matches!(parsed.scheme(), "ws" | "wss") {
        return Err(format!(
            "unsupported upstream scheme `{}` (expected ws or wss)",
            parsed.scheme()
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "upstream URL is missing host".to_string())?;

    // If no override was requested, the operator-configured `upstream_ws` is trusted.
    if requested_override.is_none_or(|s| s.trim().is_empty()) {
        return Ok(parsed);
    }

    let default_url =
        Url::parse(&cfg.upstream_ws).map_err(|e| format!("invalid configured upstream_ws: {e}"))?;
    let host_port = match parsed.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };

    let matches_default = default_url.host_str() == Some(host)
        && (default_url.port() == parsed.port() || cfg.allowed_upstreams.is_empty());
    let in_allowlist = cfg
        .allowed_upstreams
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .any(|allowed| {
            allowed.eq_ignore_ascii_case(host) || allowed.eq_ignore_ascii_case(&host_port)
        });

    if matches_default || in_allowlist {
        Ok(parsed)
    } else {
        Err(format!(
            "upstream host `{host_port}` is not in VP_WEBRTC_ALLOWED_UPSTREAMS"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_allowlist_blocks_unlisted_upstream_overrides() {
        let cfg = GatewayConfig {
            upstream_ws: "ws://worker-1:8800/ws".to_string(),
            allowed_upstreams: vec!["worker-2:8800".to_string()],
            ..Default::default()
        };

        assert!(resolve_upstream_ws(&cfg, None).is_ok());
        assert!(resolve_upstream_ws(&cfg, Some("ws://worker-2:8800/ws")).is_ok());

        let err = resolve_upstream_ws(&cfg, Some("ws://169.254.169.254/latest")).unwrap_err();
        assert!(err.contains("not in VP_WEBRTC_ALLOWED_UPSTREAMS"), "{err}");

        let bad_scheme = resolve_upstream_ws(&cfg, Some("http://worker-2:8800/ws")).unwrap_err();
        assert!(
            bad_scheme.contains("unsupported upstream scheme"),
            "{bad_scheme}"
        );
    }
}
