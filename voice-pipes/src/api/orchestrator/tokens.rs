//! Orchestrator endpoint for minting short-lived HS256 ephemeral client JWTs
//! (`POST /api/v1/tokens`).
//!
//! Protected by `VP_ADMIN_TOKEN` on the orchestrator admin router. Application
//! backends call this endpoint to mint short-lived session tokens bound to a
//! specific `sub`, optional `tenant_id`, optional `pipeline`, `scopes`, and
//! `max_session_duration_s`, so browser and mobile clients never receive
//! long-lived `VP_CLIENT_TOKEN` credentials.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use voice_pipes_sdk::TenantId;

use crate::api::auth::AuthSettings;
use crate::api::jwt::{ClientJwtClaims, JwtSigner, unix_now_secs};
use crate::api::types::{ApiResponse, OrchestratorState};

/// Request body for `POST /api/v1/tokens`.
#[derive(Debug, Clone, Deserialize)]
pub struct MintTokenRequest {
    /// Subject (end-user or client identifier). Must be non-empty.
    pub sub: String,
    /// Optional tenant identifier to cryptographically bind to the session.
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// Optional pipeline name restriction enforced by the worker.
    #[serde(default)]
    pub pipeline: Option<String>,
    /// Requested token lifetime in seconds (defaults to `[auth] jwt_default_ttl_s`).
    #[serde(default)]
    pub ttl_s: Option<u64>,
    /// Optional per-session maximum duration ceiling in seconds.
    #[serde(default)]
    pub max_session_duration_s: Option<u64>,
    /// Optional capability scopes (defaults to `["ws:connect"]`).
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
}

/// Response payload for `POST /api/v1/tokens`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MintTokenResponse {
    pub token: String,
    pub token_type: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub expires_in_s: u64,
    pub jti: String,
}

/// Pure helper that validates `req` and mints a signed token with `signer`.
/// The `aud` claim to stamp on a minted token: `[auth] jwt_audience`,
/// unless it is blank.
fn audience(auth_cfg: &AuthSettings) -> Option<String> {
    auth_cfg
        .jwt_audience
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_string)
}

pub(crate) fn mint_token_with_signer(
    req: &MintTokenRequest,
    auth_cfg: &AuthSettings,
    signer: &JwtSigner,
) -> Result<MintTokenResponse, (StatusCode, ApiResponse<()>)> {
    let sub = req.sub.trim();
    if sub.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            ApiResponse::bad_request("`sub` must not be empty"),
        ));
    }

    let tenant_id = match req.tenant_id.as_deref().map(str::trim) {
        Some("") | None => None,
        Some(raw) => match TenantId::new(raw) {
            Ok(valid) => Some(valid.as_str().to_string()),
            Err(e) => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    ApiResponse::bad_request(format!("invalid `tenant_id`: {e}")),
                ));
            }
        },
    };

    let max_ttl = auth_cfg.jwt_max_ttl_s.max(1);
    let default_ttl = auth_cfg.jwt_default_ttl_s.clamp(1, max_ttl);
    let ttl_s = req.ttl_s.unwrap_or(default_ttl);
    if ttl_s == 0 || ttl_s > max_ttl {
        return Err((
            StatusCode::BAD_REQUEST,
            ApiResponse::bad_request(format!("`ttl_s` must be between 1 and {max_ttl} seconds")),
        ));
    }

    let pipeline = req
        .pipeline
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let scopes = req
        .scopes
        .clone()
        .unwrap_or_else(|| vec!["ws:connect".to_string()]);

    let now = unix_now_secs();
    let exp = now.saturating_add(ttl_s);
    let jti = uuid::Uuid::new_v4().to_string();

    let claims = ClientJwtClaims {
        iss: signer.issuer().map(str::to_string),
        aud: audience(auth_cfg),
        sub: sub.to_string(),
        iat: now,
        exp,
        nbf: Some(now),
        jti: Some(jti.clone()),
        tenant_id,
        pipeline,
        max_session_duration_s: req.max_session_duration_s,
        scopes,
    };

    let token = signer.sign(&claims).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            ApiResponse::internal_error(format!("failed to sign JWT: {e}")),
        )
    })?;

    let expires_at =
        chrono::DateTime::from_timestamp(exp as i64, 0).unwrap_or_else(chrono::Utc::now);

    Ok(MintTokenResponse {
        token,
        token_type: "Bearer".to_string(),
        expires_at,
        expires_in_s: ttl_s,
        jti,
    })
}

/// `POST /api/v1/tokens` — mint a short-lived HS256 ephemeral client JWT.
pub(crate) async fn mint_client_token(
    State(state): State<Arc<OrchestratorState>>,
    Json(req): Json<MintTokenRequest>,
) -> Response {
    let auth_cfg = &state.config.auth;
    let Some(signer) =
        JwtSigner::from_env(&auth_cfg.client_jwt_secret_env, auth_cfg.jwt_issuer.clone())
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ApiResponse::error(
                "JWT_NOT_CONFIGURED",
                format!(
                    "ephemeral client JWT signing is not configured (set {})",
                    auth_cfg.client_jwt_secret_env
                ),
            )),
        )
            .into_response();
    };

    match mint_token_with_signer(&req, auth_cfg, &signer) {
        Ok(resp) => (StatusCode::OK, Json(ApiResponse::ok(resp))).into_response(),
        Err((status, err)) => (status, Json(err)).into_response(),
    }
}

#[cfg(test)]
#[path = "tests/tokens.rs"]
mod tests;
