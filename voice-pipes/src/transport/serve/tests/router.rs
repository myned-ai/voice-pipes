use super::{resolve_media_stream_config_with, webtransport_probe_handler};
use axum::response::IntoResponse;

#[tokio::test]
async fn webtransport_probe_is_explicitly_not_implemented() {
    let response = webtransport_probe_handler().await.into_response();
    assert_eq!(response.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
}

#[test]
fn media_stream_config_resolves_inline_custom_env_and_default_env() {
    let env = |k: &str| match k {
        "TWILIO_AUTH_TOKEN" => Some("default-env-token".to_string()),
        "CUSTOM_TWILIO_KEY" => Some("custom-env-token".to_string()),
        "CUSTOM_SIGN_KEY" => Some("custom-sign-secret".to_string()),
        _ => None,
    };

    // 1. Inline auth_token wins over both custom and default env vars.
    let inline = serde_json::json!({
        "auth_token": "inline-token",
        "auth_token_env": "CUSTOM_TWILIO_KEY"
    });
    let resolved = resolve_media_stream_config_with(&inline, Some("TWILIO_AUTH_TOKEN"), env);
    assert_eq!(resolved["auth_token"], "inline-token");

    // 2. Explicit `auth_token_env` and `stream_signing_secret_env` override default env.
    let custom = serde_json::json!({
        "auth_token_env": "CUSTOM_TWILIO_KEY",
        "stream_signing_secret_env": "CUSTOM_SIGN_KEY"
    });
    let resolved = resolve_media_stream_config_with(&custom, Some("TWILIO_AUTH_TOKEN"), env);
    assert_eq!(resolved["auth_token"], "custom-env-token");
    assert_eq!(resolved["stream_signing_secret"], "custom-sign-secret");

    // 3. Omitting both falls back to dialect's default env var (TWILIO_AUTH_TOKEN).
    let fallback = serde_json::json!({ "require_auth": true });
    let resolved = resolve_media_stream_config_with(&fallback, Some("TWILIO_AUTH_TOKEN"), env);
    assert_eq!(resolved["auth_token"], "default-env-token");

    // 4. Invalid env var names are ignored safely.
    let invalid = serde_json::json!({ "auth_token_env": "BAD NAME;rm" });
    let resolved = resolve_media_stream_config_with(&invalid, None, env);
    assert!(resolved.get("auth_token").is_none());
}

#[test]
fn ws_jwt_claims_enforce_tenant_pipeline_and_scope() {
    use super::validate_ws_jwt_claims;
    use crate::api::jwt::ClientJwtClaims;
    use axum::http::StatusCode;
    use voice_pipes_sdk::TenantId;

    let base_claims = ClientJwtClaims {
        iss: Some("vp-cloud".to_string()),
        aud: None,
        sub: "user-1".to_string(),
        iat: 100,
        exp: 400,
        nbf: None,
        jti: None,
        tenant_id: Some("acme-corp".to_string()),
        pipeline: Some("support".to_string()),
        max_session_duration_s: Some(180),
        scopes: vec!["ws:connect".to_string()],
    };

    // Valid claims with no untrusted header: binds tenant_id from JWT.
    let ok = validate_ws_jwt_claims(&base_claims, Some("support"), None).unwrap();
    assert_eq!(
        ok.tenant_id.as_ref().map(TenantId::as_str),
        Some("acme-corp")
    );
    assert_eq!(ok.auth_identity.as_deref(), Some("user-1"));
    assert_eq!(ok.max_session_duration_s, Some(180));

    // Matching untrusted tenant header is allowed.
    let same = TenantId::new("acme-corp").unwrap();
    assert!(validate_ws_jwt_claims(&base_claims, Some("support"), Some(&same)).is_ok());

    // Spoofed untrusted tenant header is rejected with 403 TENANT_MISMATCH.
    let spoofed = TenantId::new("victim-corp").unwrap();
    let err = validate_ws_jwt_claims(&base_claims, Some("support"), Some(&spoofed)).unwrap_err();
    assert_eq!(err.0, StatusCode::FORBIDDEN);
    assert_eq!(err.1, "TENANT_MISMATCH");

    // Pipeline mismatch is rejected with 403 PIPELINE_MISMATCH.
    let err = validate_ws_jwt_claims(&base_claims, Some("sales"), None).unwrap_err();
    assert_eq!(err.0, StatusCode::FORBIDDEN);
    assert_eq!(err.1, "PIPELINE_MISMATCH");

    // Missing ws:connect scope is rejected with 403 INSUFFICIENT_SCOPE.
    let mut bad_scope = base_claims.clone();
    bad_scope.scopes = vec!["metrics:read".to_string()];
    let err = validate_ws_jwt_claims(&bad_scope, Some("support"), None).unwrap_err();
    assert_eq!(err.0, StatusCode::FORBIDDEN);
    assert_eq!(err.1, "INSUFFICIENT_SCOPE");
}
