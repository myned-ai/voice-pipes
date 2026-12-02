//! RFC 9725 WHIP signaling router (`POST /whip`, `DELETE /whip/session/{id}`)
//! and Kubernetes health probes (`/healthz`, `/readyz`).

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use dashmap::DashMap;
use serde::Deserialize;
use str0m::change::SdpOffer;
use str0m::{Candidate, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;
use tower_http::cors::{Any, CorsLayer};
use tracing::{info, warn};

use crate::auth::authenticate_whip;
use crate::bridge::{BridgeParams, connect_upstream_ws, run_bridge};
use crate::config::{GatewayConfig, MAX_SDP_BYTES, resolve_upstream_ws};

/// Active WHIP session handle stored in [`GatewayState::sessions`].
#[derive(Clone, Debug)]
pub struct SessionEntry {
    pub cancel: CancellationToken,
    pub owner_tenant: Option<String>,
}

/// Shared state for the WHIP signaling server.
#[derive(Clone)]
pub struct GatewayState {
    pub config: GatewayConfig,
    pub sessions: Arc<DashMap<String, SessionEntry>>,
    pub active_sessions: Arc<AtomicUsize>,
    pub udp_port_cursor: Arc<AtomicUsize>,
    pub shutdown: CancellationToken,
}

impl std::fmt::Debug for GatewayState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayState")
            .field(
                "active_sessions",
                &self.active_sessions.load(Ordering::Relaxed),
            )
            .field("max_sessions", &self.config.max_sessions)
            .finish_non_exhaustive()
    }
}

impl GatewayState {
    /// Construct a new [`GatewayState`].
    pub fn new(config: GatewayConfig) -> Self {
        Self {
            config,
            sessions: Arc::new(DashMap::new()),
            active_sessions: Arc::new(AtomicUsize::new(0)),
            udp_port_cursor: Arc::new(AtomicUsize::new(0)),
            shutdown: CancellationToken::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct WhipQuery {
    #[serde(default)]
    pub upstream: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
}

/// Build the Axum router for the WebRTC Edge Gateway.
pub fn router(state: GatewayState) -> Router {
    let cors = build_cors(&state.config.cors_origins);
    let mw_state = state.clone();
    Router::new()
        .route(
            "/whip",
            post(whip_offer_handler).options(whip_options_handler),
        )
        .route("/whip/session/{id}", delete(whip_delete_handler))
        .route("/healthz", get(healthz_handler))
        .route("/readyz", get(readyz_handler))
        .with_state(state)
        .layer(cors)
        .layer(axum::middleware::from_fn_with_state(
            mw_state,
            attach_whip_options_headers,
        ))
}

async fn attach_whip_options_headers(
    State(state): State<GatewayState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let is_whip_options =
        req.method() == axum::http::Method::OPTIONS && req.uri().path() == "/whip";
    let mut resp = next.run(req).await;
    if is_whip_options {
        let headers = resp.headers_mut();
        headers.insert(
            header::HeaderName::from_static("accept-post"),
            HeaderValue::from_static("application/sdp"),
        );
        if !headers.contains_key(header::LINK) {
            for link in build_ice_link_headers(&state.config) {
                if let Ok(val) = HeaderValue::from_str(&link) {
                    headers.append(header::LINK, val);
                }
            }
        }
    }
    resp
}

fn build_cors(origins: &[String]) -> CorsLayer {
    use axum::http::Method;
    let methods = [Method::GET, Method::POST, Method::DELETE, Method::OPTIONS];
    let headers = [
        header::CONTENT_TYPE,
        header::AUTHORIZATION,
        header::HeaderName::from_static("x-api-key"),
    ];
    let exposed = [header::LOCATION, header::ETAG, header::LINK];
    if origins.is_empty() || origins.iter().any(|o| o.trim() == "*") {
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(methods)
            .allow_headers(headers)
            .expose_headers(exposed)
    } else {
        let parsed: Vec<_> = origins
            .iter()
            .filter_map(|o| o.trim().parse().ok())
            .collect();
        CorsLayer::new()
            .allow_origin(parsed)
            .allow_methods(methods)
            .allow_headers(headers)
            .expose_headers(exposed)
    }
}

async fn healthz_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        axum::Json(serde_json::json!({ "status": "alive" })),
    )
}

async fn readyz_handler(State(state): State<GatewayState>) -> impl IntoResponse {
    if state.shutdown.is_cancelled() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({ "status": "shutting_down" })),
        );
    }
    let active = state.active_sessions.load(Ordering::Relaxed);
    if active >= state.config.max_sessions {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({
                "status": "at_capacity",
                "active_sessions": active,
                "max_sessions": state.config.max_sessions,
            })),
        );
    }
    (
        StatusCode::OK,
        axum::Json(serde_json::json!({
            "status": "ready",
            "active_sessions": active,
            "max_sessions": state.config.max_sessions,
        })),
    )
}

fn build_ice_link_headers(cfg: &GatewayConfig) -> Vec<String> {
    let mut links = Vec::new();
    for stun in &cfg.stun_urls {
        let s = stun.trim();
        if !s.is_empty() {
            links.push(format!("<{s}>; rel=\"ice-server\""));
        }
    }
    if let Some(turn) = cfg
        .turn_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut link = format!("<{turn}>; rel=\"ice-server\"");
        if let Some(user) = cfg
            .turn_username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = write!(link, "; username=\"{user}\"");
        }
        if let Some(cred) = cfg
            .turn_credential
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = write!(
                link,
                "; credential=\"{cred}\"; credential-type=\"password\""
            );
        }
        links.push(link);
    }
    links
}

fn error_response(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        axum::Json(serde_json::json!({
            "data": null,
            "error": { "code": code, "message": message.into() }
        })),
    )
        .into_response()
}

async fn bind_session_udp(
    cfg: &GatewayConfig,
    cursor: &AtomicUsize,
) -> Result<UdpSocket, (StatusCode, &'static str, String)> {
    if cfg.udp_port_min > 0 && cfg.udp_port_max >= cfg.udp_port_min {
        let span = usize::from(cfg.udp_port_max - cfg.udp_port_min) + 1;
        let start = cursor.fetch_add(1, Ordering::Relaxed) % span;
        for offset in 0..span {
            let port_offset = u16::try_from((start + offset) % span).unwrap_or(0);
            let port = cfg.udp_port_min.saturating_add(port_offset);
            if let Ok(sock) = UdpSocket::bind(SocketAddr::new(cfg.udp_ip, port)).await {
                return Ok(sock);
            }
        }
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "UDP_PORTS_EXHAUSTED",
            format!(
                "no free UDP ports in range {}..={}",
                cfg.udp_port_min, cfg.udp_port_max
            ),
        ));
    }
    UdpSocket::bind(SocketAddr::new(cfg.udp_ip, 0))
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "UDP_BIND_FAILED",
                format!("failed to bind UDP socket: {e}"),
            )
        })
}

async fn whip_options_handler(State(state): State<GatewayState>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::HeaderName::from_static("accept-post"),
        HeaderValue::from_static("application/sdp"),
    );
    for link in build_ice_link_headers(&state.config) {
        if let Ok(val) = HeaderValue::from_str(&link) {
            headers.append(header::LINK, val);
        }
    }
    (StatusCode::NO_CONTENT, headers).into_response()
}

async fn accept_offer_and_bind(
    cfg: &GatewayConfig,
    cursor: &AtomicUsize,
    body: &[u8],
) -> Result<(Rtc, UdpSocket, SocketAddr, SocketAddr, String), (StatusCode, &'static str, String)> {
    let Ok(sdp_str) = std::str::from_utf8(body) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "INVALID_SDP",
            "SDP offer must be UTF-8".to_string(),
        ));
    };
    let offer = SdpOffer::from_sdp_string(sdp_str).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            "INVALID_SDP",
            format!("failed to parse SDP offer: {e}"),
        )
    })?;

    let udp_socket = bind_session_udp(cfg, cursor).await?;
    let local_udp_addr = udp_socket.local_addr().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "UDP_ADDR_FAILED",
            format!("failed to inspect UDP socket address: {e}"),
        )
    })?;

    let mut rtc = RtcConfig::new().build(Instant::now());
    let advertised_addr = SocketAddr::new(cfg.public_ip, local_udp_addr.port());
    let candidate = Candidate::host(advertised_addr, "udp").map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "ICE_CANDIDATE_FAILED",
            format!("invalid ICE candidate address {advertised_addr}: {e}"),
        )
    })?;
    rtc.add_local_candidate(candidate);

    let answer = rtc.sdp_api().accept_offer(offer).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            "SDP_NEGOTIATION_FAILED",
            format!("failed to accept SDP offer: {e}"),
        )
    })?;
    Ok((
        rtc,
        udp_socket,
        local_udp_addr,
        advertised_addr,
        answer.to_sdp_string(),
    ))
}

fn build_whip_response(cfg: &GatewayConfig, session_id: &str, answer_sdp: String) -> Response {
    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/sdp"),
    );
    if let Ok(loc) = HeaderValue::from_str(&format!("/whip/session/{session_id}")) {
        resp_headers.insert(header::LOCATION, loc);
    }
    if let Ok(etag) = HeaderValue::from_str(&format!("\"{session_id}\"")) {
        resp_headers.insert(header::ETAG, etag);
    }
    for link in build_ice_link_headers(cfg) {
        if let Ok(val) = HeaderValue::from_str(&link) {
            resp_headers.append(header::LINK, val);
        }
    }
    (StatusCode::CREATED, resp_headers, answer_sdp).into_response()
}

/// `POST /whip` — RFC 9725 WHIP signaling endpoint.
async fn whip_offer_handler(
    State(state): State<GatewayState>,
    Query(query): Query<WhipQuery>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let caller = match authenticate_whip(&state.config, &headers, uri.query()) {
        Ok(c) => c,
        Err((status, msg)) => return error_response(status, "UNAUTHORIZED", msg),
    };
    if state.shutdown.is_cancelled() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "SHUTTING_DOWN",
            "gateway is shutting down",
        );
    }
    if state.active_sessions.load(Ordering::Relaxed) >= state.config.max_sessions {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "CAPACITY_FULL",
            "gateway max_sessions reached",
        );
    }
    if body.len() > MAX_SDP_BYTES {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "SDP_TOO_LARGE",
            "SDP offer exceeds 64 KiB limit",
        );
    }
    let upstream_ws = match resolve_upstream_ws(&state.config, query.upstream.as_deref()) {
        Ok(u) => u,
        Err(msg) => return error_response(StatusCode::FORBIDDEN, "UPSTREAM_FORBIDDEN", msg),
    };
    let ws_stream = match connect_upstream_ws(&upstream_ws, &caller).await {
        Ok(ws) => ws,
        Err(e) => {
            warn!(upstream = %upstream_ws, error = %e, "failed to connect to upstream worker WS");
            return error_response(
                StatusCode::BAD_GATEWAY,
                "UPSTREAM_CONNECT_FAILED",
                format!("failed to connect to upstream worker: {e}"),
            );
        }
    };
    let (rtc, udp_socket, _local_udp_addr, advertised_addr, answer_sdp) =
        match accept_offer_and_bind(&state.config, &state.udp_port_cursor, &body).await {
            Ok(v) => v,
            Err((status, code, msg)) => return error_response(status, code, msg),
        };

    let session_id = uuid::Uuid::new_v4().to_string();
    let cancel = state.shutdown.child_token();
    state.sessions.insert(
        session_id.clone(),
        SessionEntry {
            cancel: cancel.clone(),
            owner_tenant: caller.tenant_id.clone(),
        },
    );
    state.active_sessions.fetch_add(1, Ordering::Relaxed);
    info!(session_id = %session_id, upstream = %upstream_ws, advertised_udp = %advertised_addr, subject = ?caller.subject, "accepted WHIP session");

    let sessions_map = Arc::clone(&state.sessions);
    let sid_cleanup = session_id.clone();
    let active_counter = Arc::clone(&state.active_sessions);
    tokio::spawn(async move {
        Box::pin(run_bridge(BridgeParams {
            session_id: sid_cleanup.clone(),
            rtc,
            udp_socket,
            // Pass `advertised_addr` (matching the ICE host candidate) rather than
            // `local_udp_addr`, which is `0.0.0.0:<port>` when bound to wildcard.
            local_udp_addr: advertised_addr,
            ws_stream,
            cancel,
            active_sessions: active_counter,
        }))
        .await;
        sessions_map.remove(&sid_cleanup);
    });

    build_whip_response(&state.config, &session_id, answer_sdp)
}

/// `DELETE /whip/session/{id}` — tear down an active WHIP session.
async fn whip_delete_handler(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let caller = match authenticate_whip(&state.config, &headers, uri.query()) {
        Ok(c) => c,
        Err((status, msg)) => return error_response(status, "UNAUTHORIZED", msg),
    };
    if let Some(entry) = state.sessions.get(&id)
        && let Some(owner) = entry.owner_tenant.as_deref()
        && caller.tenant_id.as_deref() != Some(owner)
    {
        return error_response(
            StatusCode::FORBIDDEN,
            "FORBIDDEN",
            "session belongs to another tenant",
        );
    }
    if let Some((_, entry)) = state.sessions.remove(&id) {
        entry.cancel.cancel();
        info!(session_id = %id, "WHIP session terminated via DELETE");
        StatusCode::OK.into_response()
    } else {
        warn!(session_id = %id, "DELETE for unknown WHIP session");
        error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "unknown WHIP session")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn whip_accepts_sdp_offer_returns_201_and_deletes_session() {
        str0m::crypto::from_feature_flags().install_process_default();

        // Start a mock upstream WS so WHIP connects eagerly before returning 201.
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = ws_listener.accept().await {
                let _ws = tokio_tungstenite::accept_async(stream).await;
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        });

        let cfg = GatewayConfig {
            client_token: Some("test-secret".to_string()),
            upstream_ws: format!("ws://{ws_addr}/ws"),
            ..GatewayConfig::default()
        };
        let state = GatewayState::new(cfg);
        let app = router(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        #[allow(
            clippy::disallowed_methods,
            reason = "loopback test needs no_proxy() to avoid host HTTP_PROXY"
        )]
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");

        // Build a valid browser-like SDP offer via str0m.
        let mut client_rtc = RtcConfig::new().build(Instant::now());
        let mut change = client_rtc.sdp_api();
        let _mid = change.add_media(
            str0m::media::MediaKind::Audio,
            str0m::media::Direction::SendRecv,
            None,
            None,
            None,
        );
        let _cid = change.add_channel("voice-pipes".to_string());
        let (offer, _pending) = change.apply().unwrap();
        let offer_sdp = offer.to_sdp_string();

        // Unauthenticated request must fail closed (401).
        let unauth = client
            .post(format!("{base}/whip"))
            .header("content-type", "application/sdp")
            .body(offer_sdp.clone())
            .send()
            .await
            .unwrap();
        let unauth_status = unauth.status();
        let unauth_body = unauth.text().await.unwrap();
        assert_eq!(unauth_status, 401, "body={unauth_body}");

        // Authenticated WHIP offer succeeds with 201 Created + application/sdp answer.
        let resp = client
            .post(format!("{base}/whip"))
            .bearer_auth("test-secret")
            .header("content-type", "application/sdp")
            .body(offer_sdp)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201);
        let location = resp
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(location.starts_with("/whip/session/"));
        let answer_sdp = resp.text().await.unwrap();
        assert!(answer_sdp.contains("v=0"));
        assert!(answer_sdp.contains("m=audio"));

        // DELETE tears down the session.
        let del = client
            .delete(format!("{base}{location}"))
            .bearer_auth("test-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(del.status(), 200);
    }
}
