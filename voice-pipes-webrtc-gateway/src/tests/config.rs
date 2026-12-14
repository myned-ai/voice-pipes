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
