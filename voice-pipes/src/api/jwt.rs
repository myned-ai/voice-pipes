//! Zero-dependency RFC 7519 HS256 JWT signing and verification for ephemeral
//! client session tokens.
//!
//! Designed for both standalone production apps (browsers / mobile clients that
//! must never embed a long-lived `VP_CLIENT_TOKEN`) and hosted multi-tenant
//! deployments where `tenant_id`, `sub`, `pipeline`, `scopes`, and
//! `max_session_duration_s` must be cryptographically bound to each session.
//!
//! Uses pure-Rust RFC 2104 HMAC-SHA256 over `sha2::Sha256` and URL-safe
//! unpadded Base64 — zero extra Cargo dependencies and `#![forbid(unsafe_code)]`.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum accepted raw JWT length in bytes before decoding (8 KiB).
pub const MAX_JWT_BYTES: usize = 8 * 1024;

/// Default clock-skew leeway in seconds when validating `exp` / `nbf`.
pub const DEFAULT_JWT_LEEWAY_S: u64 = 30;

/// Default TTL in seconds when minting an ephemeral client token.
pub const DEFAULT_JWT_TTL_S: u64 = 300;

/// Maximum allowed TTL in seconds when minting an ephemeral client token.
pub const DEFAULT_JWT_MAX_TTL_S: u64 = 3600;

/// Standard RFC 7519 header for HS256 JWTs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    typ: Option<String>,
}

/// Verified claims carried by an ephemeral client session JWT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientJwtClaims {
    /// Issuer identifier, validated against `[auth] jwt_issuer` when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iss: Option<String>,
    /// Subject (end-user or client identifier). Must be non-empty.
    pub sub: String,
    /// Issued-at Unix timestamp (seconds).
    pub iat: u64,
    /// Expiration Unix timestamp (seconds).
    pub exp: u64,
    /// Optional not-before Unix timestamp (seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nbf: Option<u64>,
    /// Optional unique JWT identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jti: Option<String>,
    /// Cryptographically bound tenant identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    /// Optional pipeline name restriction enforced at worker ingress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// Optional per-session maximum duration ceiling (seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_session_duration_s: Option<u64>,
    /// Optional capability scopes (e.g. `["ws:connect"]`).
    /// Empty means default client access (`ws:connect`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

impl ClientJwtClaims {
    /// Whether these claims permit the given capability scope.
    ///
    /// An empty `scopes` list permits default client scopes (backward-compatible
    /// with minimal JWTs that only carry `sub`/`exp`). When `scopes` is
    /// non-empty, either the exact scope or `"*"` must be present.
    pub fn allows_scope(&self, required: &str) -> bool {
        self.scopes.is_empty() || self.scopes.iter().any(|s| s == required || s == "*")
    }
}

/// Request extension inserted by [`crate::api::auth`] middleware when a request
/// authenticates with a verified ephemeral client JWT.
#[derive(Debug, Clone)]
pub struct VerifiedClientJwt(pub ClientJwtClaims);

/// Why JWT verification failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JwtError {
    #[error("token exceeds maximum allowed size")]
    TooLarge,
    #[error("malformed JWT structure")]
    Malformed,
    #[error("unsupported JWT algorithm (only HS256 is accepted)")]
    UnsupportedAlgorithm,
    #[error("invalid JWT signature")]
    InvalidSignature,
    #[error("token has expired")]
    Expired,
    #[error("token is not yet valid")]
    NotYetValid,
    #[error("JWT issuer mismatch")]
    InvalidIssuer,
    #[error("JWT subject (`sub`) must not be empty")]
    EmptySubject,
}

/// Verifies HS256 client JWTs against a shared signing secret.
#[derive(Clone)]
pub struct JwtVerifier {
    secret: Arc<[u8]>,
    expected_issuer: Option<String>,
    leeway_s: u64,
}

impl std::fmt::Debug for JwtVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the signing secret.
        f.debug_struct("JwtVerifier")
            .field("expected_issuer", &self.expected_issuer)
            .field("leeway_s", &self.leeway_s)
            .finish_non_exhaustive()
    }
}

impl JwtVerifier {
    /// Construct a verifier from a raw secret string.
    pub fn new(secret: impl AsRef<[u8]>, expected_issuer: Option<String>, leeway_s: u64) -> Self {
        Self {
            secret: Arc::from(secret.as_ref()),
            expected_issuer: expected_issuer
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            leeway_s,
        }
    }

    /// Resolve a verifier from the named environment variable, if set and non-empty.
    pub fn from_env(
        env_name: &str,
        expected_issuer: Option<String>,
        leeway_s: u64,
    ) -> Option<Self> {
        let secret = std::env::var(env_name)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        Some(Self::new(secret.as_bytes(), expected_issuer, leeway_s))
    }

    /// Verify a compact JWS (`header.payload.signature`) against the current wall clock.
    pub fn verify(&self, token: &str) -> Result<ClientJwtClaims, JwtError> {
        self.verify_at(token, unix_now_secs())
    }

    /// Verify a compact JWS at an explicit Unix timestamp (seconds).
    pub fn verify_at(&self, token: &str, now_secs: u64) -> Result<ClientJwtClaims, JwtError> {
        if token.len() > MAX_JWT_BYTES {
            return Err(JwtError::TooLarge);
        }

        let (signing_input, sig_b64) = token.rsplit_once('.').ok_or(JwtError::Malformed)?;
        let (header_b64, payload_b64) = signing_input.split_once('.').ok_or(JwtError::Malformed)?;
        if payload_b64.contains('.') {
            return Err(JwtError::Malformed);
        }

        // 1. Decode and validate header before trusting anything else.
        let header_bytes = URL_SAFE_NO_PAD
            .decode(header_b64.as_bytes())
            .map_err(|_err| JwtError::Malformed)?;
        let header: JwtHeader =
            serde_json::from_slice(&header_bytes).map_err(|_err| JwtError::Malformed)?;
        if header.alg != "HS256" {
            return Err(JwtError::UnsupportedAlgorithm);
        }
        if let Some(typ) = header.typ.as_deref()
            && !typ.eq_ignore_ascii_case("jwt")
        {
            return Err(JwtError::Malformed);
        }

        // 2. Constant-time HMAC-SHA256 verification.
        let presented_sig = URL_SAFE_NO_PAD
            .decode(sig_b64.as_bytes())
            .map_err(|_err| JwtError::InvalidSignature)?;
        let expected_sig = hmac_sha256(&self.secret, signing_input.as_bytes());
        if !ct_eq(&presented_sig, &expected_sig) {
            return Err(JwtError::InvalidSignature);
        }

        // 3. Decode and validate claims.
        let payload_bytes = URL_SAFE_NO_PAD
            .decode(payload_b64.as_bytes())
            .map_err(|_err| JwtError::Malformed)?;
        let claims: ClientJwtClaims =
            serde_json::from_slice(&payload_bytes).map_err(|_err| JwtError::Malformed)?;

        if claims.sub.trim().is_empty() {
            return Err(JwtError::EmptySubject);
        }

        if let Some(expected_iss) = self.expected_issuer.as_deref()
            && claims.iss.as_deref() != Some(expected_iss)
        {
            return Err(JwtError::InvalidIssuer);
        }

        if now_secs > claims.exp.saturating_add(self.leeway_s) {
            return Err(JwtError::Expired);
        }

        if let Some(nbf) = claims.nbf
            && now_secs.saturating_add(self.leeway_s) < nbf
        {
            return Err(JwtError::NotYetValid);
        }

        Ok(claims)
    }
}

/// Signs HS256 ephemeral client JWTs (used by the orchestrator's
/// `POST /api/v1/tokens` endpoint and tests).
#[derive(Clone)]
pub struct JwtSigner {
    secret: Arc<[u8]>,
    issuer: Option<String>,
}

impl std::fmt::Debug for JwtSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JwtSigner")
            .field("issuer", &self.issuer)
            .finish_non_exhaustive()
    }
}

impl JwtSigner {
    /// Construct a signer from a raw secret.
    pub fn new(secret: impl AsRef<[u8]>, issuer: Option<String>) -> Self {
        Self {
            secret: Arc::from(secret.as_ref()),
            issuer: issuer
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        }
    }

    /// Resolve a signer from the named environment variable, if set and non-empty.
    pub fn from_env(env_name: &str, issuer: Option<String>) -> Option<Self> {
        let secret = std::env::var(env_name)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())?;
        Some(Self::new(secret.as_bytes(), issuer))
    }

    /// Configured issuer string, if any.
    pub fn issuer(&self) -> Option<&str> {
        self.issuer.as_deref()
    }

    /// Sign `claims` into a compact RFC 7519 HS256 JWT.
    pub fn sign(&self, claims: &ClientJwtClaims) -> Result<String, serde_json::Error> {
        let header = JwtHeader {
            alg: "HS256".to_string(),
            typ: Some("JWT".to_string()),
        };
        let header_json = serde_json::to_vec(&header)?;
        let payload_json = serde_json::to_vec(claims)?;

        let header_b64 = URL_SAFE_NO_PAD.encode(header_json);
        let payload_b64 = URL_SAFE_NO_PAD.encode(payload_json);
        let signing_input = format!("{header_b64}.{payload_b64}");

        let sig = hmac_sha256(&self.secret, signing_input.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig);
        Ok(format!("{signing_input}.{sig_b64}"))
    }
}

/// Current Unix timestamp in seconds.
pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// RFC 2104 HMAC-SHA256 using `sha2::Sha256`.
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

/// Constant-time byte slice equality.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_claims(now: u64) -> ClientJwtClaims {
        ClientJwtClaims {
            iss: Some("voice-pipes".to_string()),
            sub: "user-42".to_string(),
            iat: now,
            exp: now + 300,
            nbf: Some(now),
            jti: Some("tok-1".to_string()),
            tenant_id: Some("acme-corp".to_string()),
            pipeline: Some("support-agent".to_string()),
            max_session_duration_s: Some(600),
            scopes: vec!["ws:connect".to_string()],
        }
    }

    #[test]
    fn sign_and_verify_round_trip() {
        let secret = b"super-secret-signing-key-32-bytes!";
        let signer = JwtSigner::new(secret, Some("voice-pipes".to_string()));
        let verifier = JwtVerifier::new(secret, Some("voice-pipes".to_string()), 30);

        let now = 1_800_000_000;
        let claims = sample_claims(now);
        let token = signer.sign(&claims).unwrap();
        let verified = verifier.verify_at(&token, now + 60).unwrap();
        assert_eq!(verified, claims);
    }

    #[test]
    fn rejects_wrong_secret_and_tampered_payload() {
        let signer = JwtSigner::new(b"secret-a", None);
        let verifier = JwtVerifier::new(b"secret-b", None, 30);
        let now = 1_800_000_000;
        let token = signer.sign(&sample_claims(now)).unwrap();
        assert_eq!(
            verifier.verify_at(&token, now),
            Err(JwtError::InvalidSignature)
        );

        // Tamper with the payload segment while keeping the original signature.
        let same_verifier = JwtVerifier::new(b"secret-a", None, 30);
        let parts: Vec<&str> = token.split('.').collect();
        let mut bad_claims = sample_claims(now);
        bad_claims.tenant_id = Some("victim-corp".to_string());
        let bad_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&bad_claims).unwrap());
        let tampered = format!("{}.{}.{}", parts[0], bad_payload, parts[2]);
        assert_eq!(
            same_verifier.verify_at(&tampered, now),
            Err(JwtError::InvalidSignature)
        );
    }

    #[test]
    fn rejects_alg_none_attack() {
        let verifier = JwtVerifier::new(b"secret", None, 30);
        let now = 1_800_000_000;
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&sample_claims(now)).unwrap());
        let forged = format!("{header}.{payload}.");
        assert_eq!(
            verifier.verify_at(&forged, now),
            Err(JwtError::UnsupportedAlgorithm)
        );
    }

    #[test]
    fn enforces_exp_nbf_and_leeway() {
        let secret = b"secret-key";
        let signer = JwtSigner::new(secret, None);
        let verifier = JwtVerifier::new(secret, None, 30);
        let now = 1_800_000_000;
        let mut claims = sample_claims(now);
        claims.nbf = Some(now + 100);
        claims.exp = now + 200;
        let token = signer.sign(&claims).unwrap();

        // Too early (outside 30s leeway)
        assert_eq!(
            verifier.verify_at(&token, now + 69),
            Err(JwtError::NotYetValid)
        );
        // Within nbf leeway
        assert!(verifier.verify_at(&token, now + 70).is_ok());
        // Within exp leeway
        assert!(verifier.verify_at(&token, now + 230).is_ok());
        // Past exp + leeway
        assert_eq!(
            verifier.verify_at(&token, now + 231),
            Err(JwtError::Expired)
        );
    }

    #[test]
    fn enforces_issuer_and_non_empty_subject() {
        let secret = b"secret-key";
        let signer = JwtSigner::new(secret, None);
        let verifier = JwtVerifier::new(secret, Some("expected-iss".to_string()), 30);
        let now = 1_800_000_000;

        let wrong_iss = signer.sign(&sample_claims(now)).unwrap();
        assert_eq!(
            verifier.verify_at(&wrong_iss, now),
            Err(JwtError::InvalidIssuer)
        );

        let mut empty_sub = sample_claims(now);
        empty_sub.iss = Some("expected-iss".to_string());
        empty_sub.sub = "   ".to_string();
        let token = signer.sign(&empty_sub).unwrap();
        assert_eq!(verifier.verify_at(&token, now), Err(JwtError::EmptySubject));
    }

    #[test]
    fn rejects_oversized_and_malformed_tokens() {
        let verifier = JwtVerifier::new(b"secret", None, 30);
        let huge = "a".repeat(MAX_JWT_BYTES + 1);
        assert_eq!(verifier.verify_at(&huge, 0), Err(JwtError::TooLarge));
        assert_eq!(verifier.verify_at("not-a-jwt", 0), Err(JwtError::Malformed));
        assert_eq!(verifier.verify_at("a.b.c.d", 0), Err(JwtError::Malformed));
    }

    #[test]
    fn scope_matching_rules() {
        let now = 1_800_000_000;
        let mut claims = sample_claims(now);
        claims.scopes.clear();
        assert!(claims.allows_scope("ws:connect"));

        claims.scopes = vec!["metrics:read".to_string()];
        assert!(!claims.allows_scope("ws:connect"));

        claims.scopes = vec!["*".to_string()];
        assert!(claims.allows_scope("ws:connect"));
    }

    #[test]
    fn hmac_handles_keys_longer_than_block_size() {
        let long_secret = vec![0x42u8; 128];
        let signer = JwtSigner::new(&long_secret, None);
        let verifier = JwtVerifier::new(&long_secret, None, 30);
        let now = 1_800_000_000;
        let token = signer.sign(&sample_claims(now)).unwrap();
        assert!(verifier.verify_at(&token, now).is_ok());
    }
}
