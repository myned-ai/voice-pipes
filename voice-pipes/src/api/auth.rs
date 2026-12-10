//! Runtime authentication layer for every network surface.
//!
//! Design: auth is a
//! **runtime flag, not a Cargo feature** — the same binary runs open in
//! dev and enforced in production. Enablement is by presence: each
//! surface names a token env var, and setting that env var turns
//! enforcement on for that surface. Nothing set → the middleware passes
//! everything through (dev mode) and a startup warning fires if the
//! listener binds a non-loopback address. Deploy configs set
//! `required = true`, which turns a *missing* token into a startup
//! failure so production can never silently run open.
//!
//! Three credentials, three trust domains:
//! - **client** (`VP_CLIENT_TOKEN`): end-user WS transport (`/ws`).
//! - **admin** (`VP_ADMIN_TOKEN`): orchestrator admin API, including
//!   host extensions (benchmarking).
//! - **internal** (`VP_INTERNAL_TOKEN`): machine-to-machine — worker
//!   registration/heartbeat/events, the worker debug API (the
//!   orchestrator proxies to it), and gRPC component servers.
//!
//! The admin and internal routers share one listener today; giving them
//! distinct tokens means an admin credential does not grant internal
//! access.
//!
//! Health probes (`/health`, `/healthz`, `/readyz`) are always open so
//! Kubernetes probes and load-balancer checks need no credentials.
//!
//! This supersedes the handshake-time sketch in `transport/auth.rs`;
//! that module's `Authenticator` trait remains for future per-user
//! token → identity mapping.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::api::jwt::{
    DEFAULT_JWT_LEEWAY_S, DEFAULT_JWT_MAX_TTL_S, DEFAULT_JWT_TTL_S, JwtError, JwtVerifier,
    VerifiedClientJwt,
};

// ── Settings ([auth] config section) ────────────────────────

fn default_client_env() -> String {
    "VP_CLIENT_TOKEN".to_string()
}
fn default_client_jwt_secret_env() -> String {
    "VP_CLIENT_JWT_SECRET".to_string()
}
fn default_admin_env() -> String {
    "VP_ADMIN_TOKEN".to_string()
}
fn default_internal_env() -> String {
    "VP_INTERNAL_TOKEN".to_string()
}
fn default_jwt_leeway_s() -> u64 {
    DEFAULT_JWT_LEEWAY_S
}
fn default_jwt_default_ttl_s() -> u64 {
    DEFAULT_JWT_TTL_S
}
fn default_jwt_max_ttl_s() -> u64 {
    DEFAULT_JWT_MAX_TTL_S
}

/// The optional `[auth]` config section. Absent section == all defaults
/// == enforcement driven purely by which env vars are set.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AuthSettings {
    /// Env var holding the static WS-client token.
    pub client_token_env: String,
    /// Env var holding the HS256 signing secret for ephemeral client JWTs.
    pub client_jwt_secret_env: String,
    /// Env var holding the admin-API token.
    pub admin_token_env: String,
    /// Env var holding the internal (machine-to-machine) token.
    pub internal_token_env: String,
    /// Optional expected `iss` claim when verifying/minting client JWTs.
    pub jwt_issuer: Option<String>,
    /// Optional `aud` claim: stamped on minted client JWTs and required on
    /// presented ones, so a token minted for one deployment is not accepted
    /// by another that shares the secret.
    pub jwt_audience: Option<String>,
    /// Clock-skew leeway in seconds when validating JWT `exp`/`nbf` (default: 30).
    pub jwt_leeway_s: u64,
    /// Default TTL in seconds when the orchestrator mints a client JWT (default: 300).
    pub jwt_default_ttl_s: u64,
    /// Maximum allowed TTL in seconds when minting a client JWT (default: 3600).
    pub jwt_max_ttl_s: u64,
    /// When true, a surface whose credential env var is unset aborts startup
    /// instead of running open. Set this in deploy configs.
    pub required: bool,
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            client_token_env: default_client_env(),
            client_jwt_secret_env: default_client_jwt_secret_env(),
            admin_token_env: default_admin_env(),
            internal_token_env: default_internal_env(),
            jwt_issuer: None,
            jwt_audience: None,
            jwt_leeway_s: default_jwt_leeway_s(),
            jwt_default_ttl_s: default_jwt_default_ttl_s(),
            jwt_max_ttl_s: default_jwt_max_ttl_s(),
            required: false,
        }
    }
}

// ── Resolved per-surface auth ───────────────────────────────

/// A resolved credential for one surface: `None` = open (dev mode).
#[derive(Clone)]
pub struct SurfaceAuth {
    token: Option<Arc<str>>,
    jwt: Option<Arc<JwtVerifier>>,
    surface: &'static str,
    env_name: String,
    jwt_env_name: Option<String>,
}

impl std::fmt::Debug for SurfaceAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print token or JWT secret values.
        f.debug_struct("SurfaceAuth")
            .field("surface", &self.surface)
            .field("env", &self.env_name)
            .field("jwt_env", &self.jwt_env_name)
            .field("enabled", &self.enabled())
            .field("jwt_enabled", &self.jwt.is_some())
            .finish_non_exhaustive()
    }
}

impl SurfaceAuth {
    /// Read the token from `env_name`. Empty/whitespace values count as
    /// unset so `VP_ADMIN_TOKEN=` in a compose file doesn't enable
    /// enforcement with an empty credential. Silent — call
    /// [`log_status`](Self::log_status) once at startup for the
    /// "authentication enabled" line.
    pub fn resolve(env_name: &str, surface: &'static str) -> Self {
        Self::from_value(env_name, surface, std::env::var(env_name).ok())
    }

    /// [`resolve`](Self::resolve) with the variable's value already read:
    /// `value` is what `env_name` held, `None` when it was unset.
    pub(crate) fn from_value(env_name: &str, surface: &'static str, value: Option<String>) -> Self {
        let token = value
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(Arc::from);
        Self {
            token,
            jwt: None,
            surface,
            env_name: env_name.to_string(),
            jwt_env_name: None,
        }
    }

    /// Resolve the client WS transport surface, enabling static bearer token
    /// (`client_token_env`) and/or ephemeral HS256 JWT (`client_jwt_secret_env`).
    pub fn resolve_client(cfg: &AuthSettings) -> Self {
        let mut auth = Self::resolve(&cfg.client_token_env, WS_TRANSPORT_SURFACE);
        auth.jwt_env_name = Some(cfg.client_jwt_secret_env.clone());
        if let Some(verifier) = JwtVerifier::from_env(
            &cfg.client_jwt_secret_env,
            cfg.jwt_issuer.clone(),
            cfg.jwt_leeway_s,
        ) {
            auth.jwt = Some(Arc::new(verifier.with_audience(cfg.jwt_audience.clone())));
        }
        auth
    }

    /// Attach a [`JwtVerifier`] directly (useful in tests and embedded setups).
    #[must_use]
    pub fn with_jwt_verifier(
        mut self,
        verifier: JwtVerifier,
        jwt_env_name: impl Into<String>,
    ) -> Self {
        self.jwt = Some(Arc::new(verifier));
        self.jwt_env_name = Some(jwt_env_name.into());
        self
    }

    /// One startup log line stating whether this surface enforces.
    pub fn log_status(&self) {
        if self.token.is_some() {
            tracing::info!(surface = self.surface, env = %self.env_name, "authentication enabled");
        }
        if self.jwt.is_some() {
            tracing::info!(
                surface = self.surface,
                env = self
                    .jwt_env_name
                    .as_deref()
                    .unwrap_or("VP_CLIENT_JWT_SECRET"),
                "ephemeral JWT authentication enabled"
            );
        }
    }

    /// A surface that never enforces (used where a caller needs a
    /// `SurfaceAuth` but the config disabled the surface entirely).
    pub fn open(surface: &'static str) -> Self {
        Self {
            token: None,
            jwt: None,
            surface,
            env_name: String::new(),
            jwt_env_name: None,
        }
    }

    pub fn enabled(&self) -> bool {
        self.token.is_some() || self.jwt.is_some()
    }

    /// Whether ephemeral JWT verification is enabled on this surface.
    pub fn jwt_enabled(&self) -> bool {
        self.jwt.is_some()
    }

    /// The static token value, for attaching to *outbound* requests to a peer
    /// that enforces the same credential.
    pub fn bearer(&self) -> Option<Arc<str>> {
        self.token.clone()
    }

    /// Fail startup when `required` is set but no credential is configured.
    pub fn enforce_required(&self, required: bool) -> anyhow::Result<()> {
        if required && !self.enabled() {
            if let Some(jwt_env) = self.jwt_env_name.as_deref() {
                anyhow::bail!(
                    "[auth] required = true but neither {} nor {} is set — refusing to serve the {} \
                     unauthenticated (set one of the env vars, or remove `required` for local development)",
                    self.env_name,
                    jwt_env,
                    self.surface
                );
            }
            anyhow::bail!(
                "[auth] required = true but {} is not set — refusing to serve the {} unauthenticated \
                 (set the env var, or remove `required` for local development)",
                self.env_name,
                self.surface
            );
        }
        Ok(())
    }

    /// Loud startup warning when an open surface binds a non-loopback
    /// address — the "you are exposed" signal for dev mode.
    pub fn warn_if_open(&self, bind: &str) {
        if !self.enabled() && !is_loopback(bind) {
            tracing::warn!(
                surface = self.surface,
                bind,
                env = %self.env_name,
                "surface is reachable from the network WITHOUT authentication — set the token \
                 env var to enable it (dev mode is fine on localhost)"
            );
        }
    }

    /// Constant-time check of a presented static token.
    pub fn check(&self, presented: Option<&str>) -> bool {
        match (&self.token, presented) {
            (None, _) if self.jwt.is_none() => true,
            (Some(expected), Some(got)) => ct_eq(expected.as_bytes(), got.as_bytes()),
            _ => false,
        }
    }
}

fn is_loopback(bind: &str) -> bool {
    let host = bind.rsplit_once(':').map_or(bind, |(h, _)| h);
    matches!(host, "127.0.0.1" | "::1" | "localhost" | "[::1]")
}

/// Constant-time byte comparison (length leak is acceptable). The one
/// comparison every credential check in the crate uses.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ── Axum middleware ─────────────────────────────────────────

/// Surface label for the worker WebSocket / telephony transport server.
pub const WS_TRANSPORT_SURFACE: &str = "WS transport";

/// Paths that stay open even on an enforced surface: Kubernetes /
/// load-balancer probes cannot carry credentials, and none of these
/// serve secrets.
const OPEN_PATHS: &[&str] = &["/health", "/healthz", "/readyz"];

/// Extract a presented token: `Authorization: Bearer …`, `X-Api-Key`,
/// or a `token`/`api_key` query parameter. Pass `query` only for the client
/// transport: a browser `WebSocket` cannot set headers, so `/ws?token=…` is
/// its only option. Everywhere else a URL is the wrong place for a
/// credential (it lands in access logs, proxies and browser history).
fn presented_token(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        return Some(v.trim().to_string());
    }
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        return Some(v.trim().to_string());
    }
    let query = query?;
    for pair in query.split('&') {
        // A flag-style pair (`?debug&token=…`) has no `=`; skip it rather
        // than giving up on the pairs after it.
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k == "token" || k == "api_key" {
            // Percent-decode the minimum that tokens realistically
            // contain; tokens we mint are URL-safe anyway.
            return Some(v.replace("%3D", "=").replace("%2B", "+"));
        }
    }
    None
}

async fn auth_middleware(
    State(auth): State<SurfaceAuth>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    if OPEN_PATHS.contains(&path) {
        return next.run(req).await;
    }
    // Carrier telephony endpoints (`/telephony/{provider}/voice` and `/ws`)
    // perform their own fail-closed cryptographic authentication (e.g.,
    // `X-Twilio-Signature` + single-use signed stream tokens) because CPaaS
    // carriers cannot send `VP_CLIENT_TOKEN`. Exempt them on the client
    // transport surface only; `/ws` and `/ws/raw` still enforce client auth.
    if auth.surface == WS_TRANSPORT_SURFACE && path.starts_with("/telephony/") {
        return next.run(req).await;
    }
    let query = (auth.surface == WS_TRANSPORT_SURFACE)
        .then(|| req.uri().query())
        .flatten();
    let presented = presented_token(req.headers(), query);
    if auth.check(presented.as_deref()) {
        return next.run(req).await;
    }
    let mut error_code = "UNAUTHENTICATED";
    let mut error_message = "missing or invalid token";
    if let (Some(verifier), Some(raw)) = (&auth.jwt, presented.as_deref()) {
        match verifier.verify(raw) {
            Ok(claims) => {
                req.extensions_mut().insert(VerifiedClientJwt(claims));
                return next.run(req).await;
            }
            Err(JwtError::Expired) => {
                error_code = "TOKEN_EXPIRED";
                error_message = "token has expired";
            }
            Err(JwtError::NotYetValid) => {
                error_code = "TOKEN_NOT_YET_VALID";
                error_message = "token is not yet valid";
            }
            Err(_) => {}
        }
    }
    tracing::debug!(
        surface = auth.surface,
        path = %req.uri().path(),
        code = error_code,
        "rejected unauthenticated request"
    );
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        axum::Json(serde_json::json!({
            "data": null,
            "error": { "code": error_code, "message": error_message }
        })),
    )
        .into_response()
}

/// Wrap `router` with token enforcement. A disabled `SurfaceAuth` adds
/// no layer at all, so dev mode has zero per-request overhead.
pub fn protect_router<S>(router: Router<S>, auth: &SurfaceAuth) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    if auth.enabled() {
        router.layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            auth_middleware,
        ))
    } else {
        router
    }
}

// ── Outbound helpers ────────────────────────────────────────

/// Bound on establishing a TCP connection to a peer of the fleet.
pub const FLEET_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// Default bound on one request to a peer of the fleet (registration,
/// heartbeat, event forwarding, the params proxy).
pub const FLEET_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Why a client for the fleet could not be built.
#[derive(Debug, thiserror::Error)]
pub enum FleetClientError {
    /// The credential holds a byte an HTTP header cannot carry; the
    /// value itself is never part of the message.
    #[error("the {surface} token in {env_name} holds a byte an HTTP header cannot carry")]
    InvalidToken {
        surface: &'static str,
        env_name: String,
        #[source]
        source: reqwest::header::InvalidHeaderValue,
    },
    /// The HTTP client itself could not be built (TLS backend, resolver).
    #[error("could not build the HTTP client for the fleet: {0}")]
    Build(#[source] reqwest::Error),
}

/// A `reqwest` client that attaches `Authorization: Bearer <token>` to
/// every request when the credential is enabled — used by workers
/// calling the orchestrator's internal API and by the orchestrator
/// proxying to worker debug APIs. Every request is bounded: a peer that
/// accepts the connection and never answers must not hold a heartbeat
/// loop or an admin request open.
///
/// # Errors
/// When the token cannot be a header value or the client cannot be
/// built. Neither falls back to a client without the bearer or the
/// bounds: such a client would be refused by every peer, or hang on one.
pub fn http_client_with_bearer(auth: &SurfaceAuth) -> Result<reqwest::Client, FleetClientError> {
    http_client_with_bearer_and_timeout(auth, FLEET_REQUEST_TIMEOUT)
}

/// [`http_client_with_bearer`] with an explicit per-request bound.
///
/// # Errors
/// As [`http_client_with_bearer`].
pub fn http_client_with_bearer_and_timeout(
    auth: &SurfaceAuth,
    request_timeout: std::time::Duration,
) -> Result<reqwest::Client, FleetClientError> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = auth.bearer() {
        let value =
            voice_pipes_net::sensitive_header(&format!("Bearer {token}")).map_err(|source| {
                FleetClientError::InvalidToken {
                    surface: auth.surface,
                    env_name: auth.env_name.clone(),
                    source,
                }
            })?;
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    voice_pipes_net::http_client(
        &voice_pipes_net::HttpOptions::request(request_timeout)
            .connect_timeout(FLEET_CONNECT_TIMEOUT)
            .default_headers(headers),
    )
    .map_err(FleetClientError::Build)
}

// ── Tests ───────────────────────────────────────────────────

#[cfg(test)]
#[path = "tests/auth.rs"]
mod tests;
