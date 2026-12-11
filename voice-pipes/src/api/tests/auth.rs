#![expect(
    clippy::disallowed_methods,
    reason = "plain clients calling the local test server; the policy under test is the server's"
)]

use super::*;
use axum::routing::get;

fn authed(token: Option<&str>) -> SurfaceAuth {
    SurfaceAuth {
        token: token.map(Arc::from),
        jwt: None,
        surface: "test",
        env_name: "VP_TEST_TOKEN".to_string(),
        jwt_env_name: None,
    }
}

/// The client transport surface: the only one that reads a token from the
/// query string.
fn transport_authed(token: Option<&str>) -> SurfaceAuth {
    SurfaceAuth {
        surface: WS_TRANSPORT_SURFACE,
        ..authed(token)
    }
}

fn app(auth: &SurfaceAuth) -> Router {
    let router = Router::new()
        .route("/secret", get(|| async { "ok" }))
        .route("/healthz", get(|| async { "alive" }));
    protect_router(router, auth)
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn open_surface_passes_everything() {
    let base = serve(app(&authed(None))).await;
    let resp = reqwest::get(format!("{base}/secret")).await.unwrap();
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn enforced_surface_rejects_missing_and_wrong_tokens() {
    let base = serve(app(&authed(Some("s3cret")))).await;
    let client = reqwest::Client::new();

    let resp = client.get(format!("{base}/secret")).send().await.unwrap();
    assert_eq!(resp.status(), 401);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "UNAUTHENTICATED");

    let resp = client
        .get(format!("{base}/secret"))
        .bearer_auth("wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

#[tokio::test]
async fn transport_surface_accepts_bearer_api_key_and_query() {
    let base = serve(app(&transport_authed(Some("s3cret")))).await;
    let client = reqwest::Client::new();

    for req in [
        client.get(format!("{base}/secret")).bearer_auth("s3cret"),
        client
            .get(format!("{base}/secret"))
            .header("x-api-key", "s3cret"),
        client.get(format!("{base}/secret?token=s3cret")),
    ] {
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status(), 200);
    }
}

/// A URL is the wrong place for an admin or internal credential: only the
/// client transport, where a browser `WebSocket` has no other way, reads it.
#[tokio::test]
async fn a_query_token_is_ignored_off_the_client_transport() {
    let base = serve(app(&authed(Some("s3cret")))).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/secret?token=s3cret"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let resp = client
        .get(format!("{base}/secret"))
        .bearer_auth("s3cret")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
}

/// A flag-style query pair before the token does not hide the token.
#[test]
fn query_token_is_found_after_a_pair_without_a_value() {
    let headers = HeaderMap::new();
    assert_eq!(
        presented_token(&headers, Some("debug&token=abc")).as_deref(),
        Some("abc")
    );
    assert_eq!(
        presented_token(&headers, Some("a=1&flag&api_key=k")).as_deref(),
        Some("k")
    );
    assert_eq!(presented_token(&headers, Some("flag")), None);
}

/// With CORS applied outside the auth layer, a browser preflight (no
/// token) is answered, and it advertises the headers and methods the
/// admin API takes.
#[tokio::test]
async fn cors_preflight_is_answered_on_an_enforced_surface() {
    let cors = crate::api::orchestrator::build_cors(&["http://ui.example".to_string()]).unwrap();
    let router = app(&authed(Some("s3cret"))).layer(cors);
    let base = serve(router).await;
    let client = reqwest::Client::new();
    let resp = client
        .request(reqwest::Method::OPTIONS, format!("{base}/secret"))
        .header("Origin", "http://ui.example")
        .header("Access-Control-Request-Method", "PATCH")
        .header(
            "Access-Control-Request-Headers",
            "authorization,content-type",
        )
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    let allow_methods = resp
        .headers()
        .get("access-control-allow-methods")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_uppercase();
    assert!(allow_methods.contains("PATCH"), "{allow_methods}");
    let allow_headers = resp
        .headers()
        .get("access-control-allow-headers")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(allow_headers.contains("authorization"), "{allow_headers}");
    // The actual request still needs the token.
    let resp = client
        .get(format!("{base}/secret"))
        .header("Origin", "http://ui.example")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

#[tokio::test]
async fn health_probes_stay_open_on_enforced_surface() {
    let base = serve(app(&authed(Some("s3cret")))).await;
    let resp = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert_eq!(resp.status(), 200);
}

/// The admin and internal routers share one listener, so
/// the separation guarantee is per-surface credentials — an admin
/// token must not unlock `/internal/*`.
#[tokio::test]
async fn admin_token_cannot_call_internal_endpoints() {
    let state = Arc::new(crate::api::types::OrchestratorState {
        config: crate::api::types::OrchestratorConfig::default(),
        workers: Arc::new(dashmap::DashMap::new()),
        sessions: Arc::new(crate::audit::InMemorySessionStore::new(10)),
        audit_store: Arc::new(crate::audit::LocalFsAuditStore::new(
            std::env::temp_dir().join("vp_auth_sep_test"),
        )),
        tap_store: None,
        start_time: std::time::Instant::now(),
        admission: Arc::default(),
        worker_client: crate::api::orchestrator::WorkerClient::default(),
    });
    let admin = protect_router(
        crate::api::orchestrator::router(Arc::clone(&state), Vec::new()),
        &authed(Some("admin-tok")),
    );
    let internal = protect_router(
        crate::api::internal::router(state),
        &authed(Some("internal-tok")),
    );
    let base = serve(admin.merge(internal)).await;
    let client = reqwest::Client::new();
    let hb = serde_json::json!({
        "worker_id": "w1",
        "capacity": { "max_concurrent": 1, "active_sessions": 0 },
    });

    // Admin token unlocks the admin surface…
    let resp = client
        .get(format!("{base}/api/v1/workers"))
        .bearer_auth("admin-tok")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // …but not the internal surface.
    let resp = client
        .post(format!("{base}/internal/workers/heartbeat"))
        .bearer_auth("admin-tok")
        .json(&hb)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // The internal token authenticates (404 = unknown worker, i.e.
    // the handler ran).
    let resp = client
        .post(format!("{base}/internal/workers/heartbeat"))
        .bearer_auth("internal-tok")
        .json(&hb)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    // No token at all: both surfaces reject.
    let resp = client
        .get(format!("{base}/api/v1/workers"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
}

#[test]
fn required_without_token_aborts_startup() {
    let auth = authed(None);
    assert!(auth.enforce_required(false).is_ok());
    let err = auth.enforce_required(true).unwrap_err().to_string();
    assert!(err.contains("VP_TEST_TOKEN"), "{err}");
    assert!(authed(Some("t")).enforce_required(true).is_ok());
}

#[test]
fn resolve_treats_empty_env_as_unset() {
    let auth = SurfaceAuth::from_value("VP_TEST_EMPTY_TOKEN", "test", Some("   ".into()));
    assert!(!auth.enabled());
    let auth = SurfaceAuth::from_value("VP_TEST_EMPTY_TOKEN", "test", None);
    assert!(!auth.enabled());
    let auth = SurfaceAuth::from_value("VP_TEST_EMPTY_TOKEN", "test", Some(" t ".into()));
    assert!(auth.enabled());
}

#[test]
fn debug_never_prints_the_token() {
    let auth = authed(Some("super-secret-value"));
    let s = format!("{auth:?}");
    assert!(!s.contains("super-secret-value"), "{s}");
}

#[test]
fn settings_default_and_toml_roundtrip() {
    let s: AuthSettings = toml::from_str("").unwrap();
    assert_eq!(s, AuthSettings::default());
    assert!(!s.required);
    let s: AuthSettings =
        toml::from_str("required = true\nadmin_token_env = \"MY_ADMIN\"").unwrap();
    assert!(s.required);
    assert_eq!(s.admin_token_env, "MY_ADMIN");
}

#[test]
fn fleet_client_refuses_a_token_no_header_can_carry() {
    let auth = authed(Some("line\nbreak"));
    let err = http_client_with_bearer(&auth).expect_err("a token with a newline");
    let message = err.to_string();
    assert!(matches!(err, FleetClientError::InvalidToken { .. }));
    assert!(message.contains("VP_TEST_TOKEN"), "{message}");
    assert!(!message.contains("line"), "the token leaked: {message}");
}

#[test]
fn fleet_client_builds_with_a_valid_token_and_without_one() {
    assert!(http_client_with_bearer(&authed(Some("abc123"))).is_ok());
    assert!(http_client_with_bearer(&authed(None)).is_ok());
}

#[tokio::test]
async fn jwt_only_surface_verifies_tokens_and_attaches_claims() {
    use crate::api::jwt::{
        ClientJwtClaims, JwtSigner, JwtVerifier, VerifiedClientJwt, unix_now_secs,
    };
    use axum::Extension;

    let secret = b"jwt-middleware-test-secret";
    let signer = JwtSigner::new(secret, Some("vp-test".to_string()));
    let verifier = JwtVerifier::new(secret, Some("vp-test".to_string()), 30);

    let auth = transport_authed(None).with_jwt_verifier(verifier, "VP_CLIENT_JWT_SECRET");
    assert!(auth.enabled());
    assert!(auth.jwt_enabled());
    assert!(auth.enforce_required(true).is_ok());

    let router = Router::new().route(
        "/whoami",
        get(|ext: Option<Extension<VerifiedClientJwt>>| async move {
            match ext {
                Some(Extension(VerifiedClientJwt(c))) => {
                    format!("{}:{}", c.sub, c.tenant_id.unwrap_or_default())
                }
                None => "static".to_string(),
            }
        }),
    );
    let base = serve(protect_router(router, &auth)).await;
    let client = reqwest::Client::new();

    let now = unix_now_secs();
    let valid_token = signer
        .sign(&ClientJwtClaims {
            iss: Some("vp-test".to_string()),
            aud: None,
            sub: "alice".to_string(),
            iat: now,
            exp: now + 300,
            nbf: Some(now),
            jti: Some("jti-1".to_string()),
            tenant_id: Some("acme-corp".to_string()),
            pipeline: None,
            max_session_duration_s: Some(120),
            scopes: vec!["ws:connect".to_string()],
        })
        .unwrap();

    // Bearer header works and attaches verified claims.
    let resp = client
        .get(format!("{base}/whoami"))
        .bearer_auth(&valid_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "alice:acme-corp");

    // Query param (`?token=`) also works for browser WebSockets.
    let resp = client
        .get(format!("{base}/whoami?token={valid_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "alice:acme-corp");

    // Expired JWT returns 401 with TOKEN_EXPIRED code.
    let expired_token = signer
        .sign(&ClientJwtClaims {
            iss: Some("vp-test".to_string()),
            aud: None,
            sub: "alice".to_string(),
            iat: now.saturating_sub(600),
            exp: now.saturating_sub(120),
            nbf: None,
            jti: None,
            tenant_id: None,
            pipeline: None,
            max_session_duration_s: None,
            scopes: Vec::new(),
        })
        .unwrap();
    let resp = client
        .get(format!("{base}/whoami"))
        .bearer_auth(&expired_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "TOKEN_EXPIRED");
}

#[tokio::test]
async fn dual_mode_surface_accepts_both_static_token_and_jwt() {
    use crate::api::jwt::{ClientJwtClaims, JwtSigner, JwtVerifier, unix_now_secs};

    let secret = b"dual-mode-secret";
    let signer = JwtSigner::new(secret, None);
    let verifier = JwtVerifier::new(secret, None, 30);
    let auth = authed(Some("legacy-static")).with_jwt_verifier(verifier, "VP_CLIENT_JWT_SECRET");
    let base = serve(app(&auth)).await;
    let client = reqwest::Client::new();

    // Legacy static token still works.
    let resp = client
        .get(format!("{base}/secret"))
        .bearer_auth("legacy-static")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Ephemeral JWT also works.
    let now = unix_now_secs();
    let jwt = signer
        .sign(&ClientJwtClaims {
            iss: None,
            aud: None,
            sub: "bob".to_string(),
            iat: now,
            exp: now + 60,
            nbf: None,
            jti: None,
            tenant_id: None,
            pipeline: None,
            max_session_duration_s: None,
            scopes: Vec::new(),
        })
        .unwrap();
    let resp = client
        .get(format!("{base}/secret"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
}

/// What a preflight from `origin` is told about its origin by a CORS layer
/// built from `origins`.
async fn preflight_allow_origin(origins: &[&str], origin: &str) -> Option<String> {
    let origins: Vec<String> = origins.iter().map(ToString::to_string).collect();
    let cors = crate::api::orchestrator::build_cors(&origins).unwrap();
    let base = serve(app(&authed(None)).layer(cors)).await;
    let resp = reqwest::Client::new()
        .request(reqwest::Method::OPTIONS, format!("{base}/secret"))
        .header("Origin", origin)
        .header("Access-Control-Request-Method", "GET")
        .send()
        .await
        .unwrap();
    resp.headers()
        .get("access-control-allow-origin")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// CORS fails closed: no list means no cross-origin caller, and only an
/// explicit `"*"` opens the surface to every origin.
#[tokio::test]
async fn cors_allows_only_what_the_list_names() {
    assert_eq!(
        preflight_allow_origin(&[], "http://evil.example").await,
        None
    );
    assert_eq!(
        preflight_allow_origin(&["http://ui.example"], "http://evil.example").await,
        None
    );
    assert_eq!(
        preflight_allow_origin(&["http://ui.example"], "http://ui.example").await,
        Some("http://ui.example".into())
    );
    assert_eq!(
        preflight_allow_origin(&["*"], "http://evil.example").await,
        Some("*".into())
    );
}

/// An entry that is not an origin stops startup; it is not dropped to leave
/// a shorter list than the operator wrote.
#[test]
fn cors_refuses_an_entry_that_is_not_an_origin() {
    for bad in ["localhost:3000", "ui.example", "", "http://ui.example\nx"] {
        let err = crate::api::orchestrator::build_cors(&[bad.to_string()]);
        assert!(err.is_err(), "{bad:?} accepted");
    }
    assert!(crate::api::orchestrator::build_cors(&[" https://ui.example ".to_string()]).is_ok());
}
