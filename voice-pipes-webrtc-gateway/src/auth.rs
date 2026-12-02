//! Fail-closed client authentication for the WebRTC Edge Gateway.
//!
//! Supports static `VP_CLIENT_TOKEN` and/or HS256 Ephemeral Client JWTs
//! (`VP_CLIENT_JWT_SECRET`), enforcing `webrtc:connect` / `ws:connect` / `*`
//! scopes and forwarding the presented `Authorization: Bearer ...` token to
//! the upstream `voice-pipes` worker WebSocket.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::GatewayConfig;

const MAX_JWT_BYTES: usize = 8 * 1024;
const JWT_LEEWAY_S: u64 = 30;

#[derive(Debug, Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    typ: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwtClaims {
    #[serde(default)]
    iss: Option<String>,
    sub: String,
    exp: u64,
    #[serde(default)]
    nbf: Option<u64>,
    #[serde(default)]
    tenant_id: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
}

/// Authenticated caller context extracted from `POST /whip`.
#[derive(Debug, Clone)]
pub struct AuthenticatedCaller {
    /// Raw bearer token to forward to the upstream worker `/ws` upgrade.
    pub bearer_token: Option<String>,
    /// Verified tenant ID (from JWT `tenant_id` if present).
    pub tenant_id: Option<String>,
    /// Verified subject (`sub`) for logging/diagnostics.
    pub subject: Option<String>,
}

/// Extract `Authorization: Bearer ...` or `X-Api-Key` or `?token=...`.
pub fn extract_bearer(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let query = query?;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if (k == "token" || k == "api_key") && !v.is_empty() {
            return Some(v.replace("%3D", "=").replace("%2B", "+"));
        }
    }
    None
}

/// Validate the presented credential against `GatewayConfig`.
pub fn authenticate_whip(
    cfg: &GatewayConfig,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<AuthenticatedCaller, (StatusCode, String)> {
    let static_tok = cfg
        .client_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let jwt_secret = cfg
        .client_jwt_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let presented = extract_bearer(headers, query);

    // Open dev mode when neither credential is configured (unless auth_required).
    if static_tok.is_none() && jwt_secret.is_none() {
        if cfg.auth_required {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "gateway auth_required=true but no credentials configured".to_string(),
            ));
        }
        return Ok(AuthenticatedCaller {
            bearer_token: presented,
            tenant_id: None,
            subject: None,
        });
    }

    let Some(token) = presented else {
        return Err((StatusCode::UNAUTHORIZED, "missing bearer token".to_string()));
    };

    if let Some(expected) = static_tok
        && ct_eq(expected.as_bytes(), token.as_bytes())
    {
        return Ok(AuthenticatedCaller {
            bearer_token: Some(token),
            tenant_id: None,
            subject: Some("static-client".to_string()),
        });
    }

    if let Some(secret) = jwt_secret {
        let claims = verify_hs256_jwt(&token, secret.as_bytes(), cfg.jwt_issuer.as_deref())?;
        let has_scope = claims.scopes.is_empty()
            || claims
                .scopes
                .iter()
                .any(|s| s == "webrtc:connect" || s == "ws:connect" || s == "*");
        if !has_scope {
            return Err((
                StatusCode::FORBIDDEN,
                "token does not grant `webrtc:connect` or `ws:connect` scope".to_string(),
            ));
        }
        return Ok(AuthenticatedCaller {
            bearer_token: Some(token),
            tenant_id: claims.tenant_id,
            subject: Some(claims.sub),
        });
    }

    Err((StatusCode::UNAUTHORIZED, "invalid bearer token".to_string()))
}

fn verify_hs256_jwt(
    token: &str,
    secret: &[u8],
    expected_issuer: Option<&str>,
) -> Result<JwtClaims, (StatusCode, String)> {
    if token.len() > MAX_JWT_BYTES {
        return Err((StatusCode::UNAUTHORIZED, "token too large".to_string()));
    }
    let (signing_input, sig_b64) = token
        .rsplit_once('.')
        .ok_or_else(|| (StatusCode::UNAUTHORIZED, "malformed JWT".to_string()))?;
    let (header_b64, payload_b64) = signing_input
        .split_once('.')
        .ok_or_else(|| (StatusCode::UNAUTHORIZED, "malformed JWT".to_string()))?;
    if payload_b64.contains('.') {
        return Err((StatusCode::UNAUTHORIZED, "malformed JWT".to_string()));
    }

    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64.as_bytes())
        .map_err(|_err| (StatusCode::UNAUTHORIZED, "malformed JWT header".to_string()))?;
    let header: JwtHeader = serde_json::from_slice(&header_bytes)
        .map_err(|_err| (StatusCode::UNAUTHORIZED, "malformed JWT header".to_string()))?;
    if header.alg != "HS256" {
        return Err((
            StatusCode::UNAUTHORIZED,
            "unsupported JWT algorithm".to_string(),
        ));
    }
    if let Some(typ) = header.typ.as_deref()
        && !typ.eq_ignore_ascii_case("jwt")
    {
        return Err((StatusCode::UNAUTHORIZED, "malformed JWT type".to_string()));
    }

    let presented_sig = URL_SAFE_NO_PAD.decode(sig_b64.as_bytes()).map_err(|_err| {
        (
            StatusCode::UNAUTHORIZED,
            "invalid JWT signature".to_string(),
        )
    })?;
    let expected_sig = hmac_sha256(secret, signing_input.as_bytes());
    if !ct_eq(&presented_sig, &expected_sig) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "invalid JWT signature".to_string(),
        ));
    }

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64.as_bytes())
        .map_err(|_err| {
            (
                StatusCode::UNAUTHORIZED,
                "malformed JWT payload".to_string(),
            )
        })?;
    let claims: JwtClaims = serde_json::from_slice(&payload_bytes).map_err(|_err| {
        (
            StatusCode::UNAUTHORIZED,
            "malformed JWT payload".to_string(),
        )
    })?;

    if claims.sub.trim().is_empty() {
        return Err((StatusCode::UNAUTHORIZED, "empty JWT subject".to_string()));
    }
    if let Some(iss) = expected_issuer.map(str::trim).filter(|s| !s.is_empty())
        && claims.iss.as_deref() != Some(iss)
    {
        return Err((StatusCode::UNAUTHORIZED, "JWT issuer mismatch".to_string()));
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if now > claims.exp.saturating_add(JWT_LEEWAY_S) {
        return Err((StatusCode::UNAUTHORIZED, "token has expired".to_string()));
    }
    if let Some(nbf) = claims.nbf
        && now.saturating_add(JWT_LEEWAY_S) < nbf
    {
        return Err((
            StatusCode::UNAUTHORIZED,
            "token is not yet valid".to_string(),
        ));
    }
    Ok(claims)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = Sha256::digest(key);
        if let Some(dst) = k_block.get_mut(..32) {
            dst.copy_from_slice(&hashed);
        }
    } else if let Some(dst) = k_block.get_mut(..key.len()) {
        dst.copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5Cu8; BLOCK];
    for ((k, ip), op) in k_block.iter().zip(ipad.iter_mut()).zip(opad.iter_mut()) {
        *ip ^= *k;
        *op ^= *k;
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
