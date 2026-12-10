use super::*;
use crate::api::jwt::JwtVerifier;

#[test]
fn mint_and_verify_round_trip() {
    let cfg = AuthSettings {
        jwt_issuer: Some("vp-cloud".to_string()),
        jwt_default_ttl_s: 300,
        jwt_max_ttl_s: 900,
        ..AuthSettings::default()
    };
    let signer = JwtSigner::new(b"shared-secret-key", cfg.jwt_issuer.clone());
    let verifier = JwtVerifier::new(b"shared-secret-key", cfg.jwt_issuer.clone(), 30);

    let req = MintTokenRequest {
        sub: "user-99".to_string(),
        tenant_id: Some("acme-corp".to_string()),
        pipeline: Some("support".to_string()),
        ttl_s: Some(120),
        max_session_duration_s: Some(600),
        scopes: None,
    };

    let minted = mint_token_with_signer(&req, &cfg, &signer).unwrap();
    assert_eq!(minted.token_type, "Bearer");
    assert_eq!(minted.expires_in_s, 120);

    let claims = verifier.verify(&minted.token).unwrap();
    assert_eq!(claims.sub, "user-99");
    assert_eq!(claims.tenant_id.as_deref(), Some("acme-corp"));
    assert_eq!(claims.pipeline.as_deref(), Some("support"));
    assert_eq!(claims.max_session_duration_s, Some(600));
    assert_eq!(claims.scopes, vec!["ws:connect".to_string()]);
    assert_eq!(claims.iss.as_deref(), Some("vp-cloud"));
}

#[test]
fn rejects_invalid_inputs() {
    let cfg = AuthSettings {
        jwt_max_ttl_s: 600,
        ..AuthSettings::default()
    };
    let signer = JwtSigner::new(b"secret", None);

    // Empty sub
    let err = mint_token_with_signer(
        &MintTokenRequest {
            sub: "  ".to_string(),
            tenant_id: None,
            pipeline: None,
            ttl_s: None,
            max_session_duration_s: None,
            scopes: None,
        },
        &cfg,
        &signer,
    )
    .unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_REQUEST);

    // Path-traversal tenant_id
    let err = mint_token_with_signer(
        &MintTokenRequest {
            sub: "u1".to_string(),
            tenant_id: Some("../evil".to_string()),
            pipeline: None,
            ttl_s: None,
            max_session_duration_s: None,
            scopes: None,
        },
        &cfg,
        &signer,
    )
    .unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_REQUEST);

    // Exceeds max TTL
    let err = mint_token_with_signer(
        &MintTokenRequest {
            sub: "u1".to_string(),
            tenant_id: None,
            pipeline: None,
            ttl_s: Some(601),
            max_session_duration_s: None,
            scopes: None,
        },
        &cfg,
        &signer,
    )
    .unwrap_err();
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
}
