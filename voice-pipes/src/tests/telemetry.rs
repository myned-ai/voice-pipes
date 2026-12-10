use super::is_allowed_otlp_endpoint;

#[test]
fn otlp_endpoint_enforces_tls_for_remote_hosts() {
    assert!(is_allowed_otlp_endpoint(
        "https://otel.example.com/v1/traces"
    ));
    assert!(is_allowed_otlp_endpoint("http://localhost:4318/v1/traces"));
    assert!(is_allowed_otlp_endpoint("http://127.0.0.1:4317"));
    assert!(is_allowed_otlp_endpoint("http://[::1]:4318"));
    assert!(!is_allowed_otlp_endpoint(
        "http://otel.example.com/v1/traces"
    ));
    assert!(!is_allowed_otlp_endpoint("http://10.0.0.5:4318"));
    assert!(!is_allowed_otlp_endpoint("ftp://example.com"));
}
