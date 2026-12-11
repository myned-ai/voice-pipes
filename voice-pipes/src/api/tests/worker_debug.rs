use std::collections::VecDeque;
use std::time::Instant;

use chrono::Utc;

use super::*;
use crate::api::param_schema::{ParamDescriptor, ParamValueType};
use crate::api::param_store::{AtomicParamStore, ParamRegistry};
use crate::api::types::{SessionStatus, VadInfo, WorkerConfig};
use crate::audit::store::{AuditStore, LocalFsAuditStore};
use crate::config::PipelineConfig;

const CONFIG: &str = r#"
[pipeline]
name = "debug-api-test"

[stt]
provider = "parakeet-tdt"
model_dir = "models/parakeet-tdt"

[tts]
provider = "piper"
model = "models/en_US-lessac-medium.onnx"
"#;

/// A worker state over `captures` (or with audit off), with `turns`
/// completed turns in its history and one tunable component, `vad`.
fn state_with(captures: Option<&std::path::Path>, turns: usize) -> Arc<WorkerState> {
    let config: PipelineConfig = toml::from_str(CONFIG).expect("test config parses");
    let history: VecDeque<TurnRecord> = (0..turns).map(turn).collect();

    let registry = ParamRegistry::new();
    registry.register(
        "vad",
        vec![ParamDescriptor::mutable_float(
            "threshold",
            "Threshold",
            "",
            0.0,
            1.0,
        )],
        Arc::new(AtomicParamStore::builder().float("threshold", 0.5).build()),
    );

    Arc::new(WorkerState {
        worker_id: "worker-under-test".to_string(),
        config,
        worker_config: WorkerConfig::default(),
        audit_store: captures
            .map(|dir| Arc::new(LocalFsAuditStore::new(dir.to_path_buf())) as Arc<dyn AuditStore>),
        tap_store: Arc::new(LocalFsAuditStore::new(std::env::temp_dir())),
        start_time: Instant::now(),
        local_sessions: Arc::new(parking_lot::RwLock::new(history)),
        live_sessions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        vad_backend: "energy".to_string(),
        vad_info: VadInfo {
            mode: "energy".to_string(),
            backend: "energy".to_string(),
            model: None,
            threshold: 0.5,
            neg_threshold: 0.35,
            min_speech_ms: 250,
            min_silence_ms: 100,
        },
        provider_facts: std::sync::OnceLock::new(),
        param_registry: Arc::new(registry),
        component_registry: Arc::new(crate::component::ComponentRegistry::new()),
    })
}

fn turn(n: usize) -> TurnRecord {
    TurnRecord {
        id: format!("turn-{n}"),
        session_id: "session-1".to_string(),
        worker_id: "worker-under-test".to_string(),
        started_at: Utc::now(),
        completed_at: Some(Utc::now()),
        status: SessionStatus::Completed,
        total_ms: Some(100),
        stt_provider: None,
        tts_provider: None,
        text_preview: None,
        otel_trace_id: None,
        error: None,
        detail: None,
        pipeline_name: None,
        pipeline_config_hash: None,
        tags: vec![],
        events: vec![],
    }
}

fn sessions_query(page: Option<usize>, per_page: Option<usize>) -> SessionsQuery {
    serde_json::from_value(serde_json::json!({ "page": page, "per_page": per_page }))
        .expect("a sessions query")
}

fn files_query(page: Option<usize>, per_page: Option<usize>) -> AuditFilesQuery {
    serde_json::from_value(serde_json::json!({ "page": page, "per_page": per_page }))
        .expect("an audit files query")
}

async fn body_json(response: Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("a body under a megabyte");
    serde_json::from_slice(&bytes).expect("a JSON body")
}

async fn body_text(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("a body under a megabyte");
    String::from_utf8(bytes.to_vec()).expect("a text body")
}

fn patch(component: &str, key: &str, value: serde_json::Value) -> Json<PatchParamsReq> {
    Json(PatchParamsReq {
        component: component.to_string(),
        key: key.to_string(),
        value,
    })
}

// ── GET /debug/sessions ─────────────────────────────────────

#[tokio::test]
async fn sessions_default_to_the_first_page_of_fifty() {
    let state = state_with(None, 60);
    let Json(response) = sessions(State(state), Query(sessions_query(None, None))).await;
    let page = response.data.expect("data");
    assert_eq!((page.total, page.page, page.per_page), (60, 1, 50));
    assert_eq!(page.items.len(), 50);
    assert_eq!(page.items.first().map(|t| t.id.as_str()), Some("turn-0"));
}

/// The page size is the caller's to ask for and the server's to cap: no
/// request makes one response carry the whole history.
#[tokio::test]
async fn a_page_size_over_the_cap_is_capped() {
    let state = state_with(None, 250);
    let Json(response) = sessions(
        State(state),
        Query(sessions_query(Some(1), Some(usize::MAX))),
    )
    .await;
    let page = response.data.expect("data");
    assert_eq!(page.per_page, 200);
    assert_eq!(page.items.len(), 200);
    assert_eq!(page.total, 250);
}

/// Page 0 reads as page 1, and a page number whose offset overflows is an
/// empty page, not a panic.
#[tokio::test]
async fn page_numbers_out_of_range_are_harmless() {
    let state = state_with(None, 5);
    let Json(first) = sessions(
        State(Arc::clone(&state)),
        Query(sessions_query(Some(0), None)),
    )
    .await;
    let first = first.data.expect("data");
    assert_eq!((first.page, first.items.len()), (1, 5));

    let Json(far) = sessions(
        State(Arc::clone(&state)),
        Query(sessions_query(Some(usize::MAX), Some(200))),
    )
    .await;
    let far = far.data.expect("data");
    assert_eq!((far.total, far.items.len()), (5, 0));

    let Json(none) = sessions(State(state), Query(sessions_query(Some(1), Some(0)))).await;
    assert_eq!(none.data.expect("data").items.len(), 0);
}

#[tokio::test]
async fn the_second_page_starts_where_the_first_ended() {
    let state = state_with(None, 5);
    let Json(response) = sessions(State(state), Query(sessions_query(Some(2), Some(2)))).await;
    let ids: Vec<_> = response
        .data
        .expect("data")
        .items
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(ids, ["turn-2", "turn-3"]);
}

// ── GET /debug/audit/files ──────────────────────────────────

#[tokio::test]
async fn audit_files_are_empty_when_audit_is_off() {
    let state = state_with(None, 0);
    let Json(response) = audit_files(State(state), Query(files_query(None, None))).await;
    let page = response.data.expect("data");
    assert_eq!((page.total, page.items.len()), (0, 0));
}

#[tokio::test]
async fn audit_files_are_listed_filtered_and_capped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = state_with(Some(dir.path()), 0);
    let store = state.audit_store.as_ref().expect("a store");
    store
        .put("20260101T000000_sessA.jsonl", b"{}\n")
        .await
        .expect("put");
    store
        .put("20260101T000001_sessA.wav", b"RIFF")
        .await
        .expect("put");
    store
        .put("20260101T000002_sessB.jsonl", b"{}\n")
        .await
        .expect("put");

    let Json(all) = audit_files(
        State(Arc::clone(&state)),
        Query(files_query(None, Some(usize::MAX))),
    )
    .await;
    let all = all.data.expect("data");
    assert_eq!((all.total, all.per_page), (3, 200));

    let query: AuditFilesQuery =
        serde_json::from_value(serde_json::json!({ "session_id": "sessA", "type": "jsonl" }))
            .expect("a filtered query");
    let Json(filtered) = audit_files(State(state), Query(query)).await;
    let names: Vec<_> = filtered
        .data
        .expect("data")
        .items
        .into_iter()
        .map(|f| f.filename)
        .collect();
    assert_eq!(names, ["20260101T000000_sessA.jsonl"]);
}

// ── GET /debug/audit/files/{filename} ───────────────────────

#[tokio::test]
async fn a_download_without_audit_is_not_found() {
    let state = state_with(None, 0);
    let response = audit_file_download(State(state), axum::extract::Path("a.jsonl".into())).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_capture_is_served_with_its_type() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = state_with(Some(dir.path()), 0);
    let store = state.audit_store.as_ref().expect("a store");
    store.put("t_s.jsonl", b"{\"a\":1}\n").await.expect("put");
    store.put("t_s.WAV", b"RIFF").await.expect("put");

    let lines = audit_file_download(
        State(Arc::clone(&state)),
        axum::extract::Path("t_s.jsonl".into()),
    )
    .await;
    assert_eq!(lines.status(), StatusCode::OK);
    assert_eq!(
        lines
            .headers()
            .get("content-type")
            .map(axum::http::HeaderValue::as_bytes),
        Some(&b"text/plain; charset=utf-8"[..])
    );
    assert_eq!(body_text(lines).await, "{\"a\":1}\n");

    let audio = audit_file_download(State(state), axum::extract::Path("t_s.WAV".into())).await;
    assert_eq!(
        audio
            .headers()
            .get("content-type")
            .map(axum::http::HeaderValue::as_bytes),
        Some(&b"audio/wav"[..])
    );
}

/// A file name is a key under the captures directory and nothing else:
/// every way of naming a file outside it is refused as a bad request, and
/// a secret placed next to the directory is never read.
#[tokio::test]
async fn a_download_cannot_leave_the_captures_directory() {
    let root = tempfile::tempdir().expect("tempdir");
    let captures = root.path().join("captures");
    std::fs::create_dir(&captures).expect("captures dir");
    std::fs::write(root.path().join("secret.txt"), "do not serve").expect("secret");
    let state = state_with(Some(&captures), 0);
    let outside = root.path().join("secret.txt");
    let absolute = outside.to_string_lossy().into_owned();

    for name in [
        "../secret.txt",
        "..\\secret.txt",
        "a/../../secret.txt",
        "./../secret.txt",
        "/etc/passwd",
        "C:\\Windows\\win.ini",
        "c:secret.txt",
        "\\\\host\\share\\secret.txt",
        "a//b",
        absolute.as_str(),
    ] {
        let response = audit_file_download(
            State(Arc::clone(&state)),
            axum::extract::Path(name.to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name:?}");
        let body = body_text(response).await;
        assert!(!body.contains("do not serve"), "{name:?} leaked the file");
    }

    let missing = audit_file_download(State(state), axum::extract::Path("nope.jsonl".into())).await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

// ── PATCH /debug/params ─────────────────────────────────────

#[tokio::test]
async fn a_valid_change_is_applied_and_echoed() {
    let state = state_with(None, 0);
    let response = patch_params(
        State(Arc::clone(&state)),
        patch("vad", "threshold", serde_json::json!(0.8)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["data"]["applied"], true);
    assert_eq!(body["data"]["component"], "vad");
    assert_eq!(body["data"]["value"], 0.8);
    let stored = state.param_registry.get("vad", "threshold").await;
    assert!(
        matches!(stored, Some(crate::api::param_schema::ParamValue::Float(v)) if (v - 0.8).abs() < 1e-9)
    );
}

/// What a caller gets wrong is a 4xx that says which thing was wrong, and
/// the stored value does not move.
#[tokio::test]
async fn a_bad_change_is_refused_with_the_right_status() {
    let state = state_with(None, 0);
    let cases = [
        (
            "nope",
            "threshold",
            serde_json::json!(0.8),
            StatusCode::NOT_FOUND,
        ),
        ("vad", "nope", serde_json::json!(0.8), StatusCode::NOT_FOUND),
        (
            "vad",
            "threshold",
            serde_json::json!(7.0),
            StatusCode::BAD_REQUEST,
        ),
        (
            "vad",
            "threshold",
            serde_json::json!(-0.1),
            StatusCode::BAD_REQUEST,
        ),
        (
            "vad",
            "threshold",
            serde_json::json!("high"),
            StatusCode::BAD_REQUEST,
        ),
        (
            "vad",
            "threshold",
            serde_json::json!(null),
            StatusCode::BAD_REQUEST,
        ),
        (
            "vad",
            "threshold",
            serde_json::json!({"$gt": 0}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "vad",
            "threshold",
            serde_json::json!([0.8]),
            StatusCode::BAD_REQUEST,
        ),
    ];
    for (component, key, value, expected) in cases {
        let shown = value.to_string();
        let response = patch_params(State(Arc::clone(&state)), patch(component, key, value)).await;
        assert_eq!(response.status(), expected, "{component}.{key} = {shown}");
        let body = body_json(response).await;
        assert!(body["data"].is_null(), "{component}.{key} = {shown}");
        assert!(
            body["error"]["message"].is_string(),
            "{component}.{key} = {shown}"
        );
    }
    let stored = state.param_registry.get("vad", "threshold").await;
    assert!(
        matches!(stored, Some(crate::api::param_schema::ParamValue::Float(v)) if (v - 0.5).abs() < 1e-9)
    );
}

#[tokio::test]
async fn every_parameter_error_has_a_status() {
    let cases = [
        (
            ParamError::UnknownComponent("x".into()),
            StatusCode::NOT_FOUND,
        ),
        (ParamError::UnknownKey("x".into()), StatusCode::NOT_FOUND),
        (ParamError::Immutable, StatusCode::BAD_REQUEST),
        (
            ParamError::TypeMismatch {
                expected: ParamValueType::Float,
                got: "string",
            },
            StatusCode::BAD_REQUEST,
        ),
        (
            ParamError::OutOfRange {
                value: 2.0,
                min: Some(0.0),
                max: Some(1.0),
            },
            StatusCode::BAD_REQUEST,
        ),
        (
            ParamError::NotInOptions(vec!["a".into()]),
            StatusCode::BAD_REQUEST,
        ),
        (
            ParamError::Remote("component server gone".into()),
            StatusCode::BAD_GATEWAY,
        ),
    ];
    for (error, expected) in cases {
        let shown = error.to_string();
        let response = param_error_to_response(&error);
        assert_eq!(response.status(), expected, "{shown}");
        assert_eq!(body_json(response).await["error"]["message"], shown);
    }
}

// ── GET /debug/health, /debug/config, /debug/providers ──────

/// With no component registered yet, health reports what is configured
/// and leaves the counters out: nothing has been counted, so nothing is
/// reported as zero.
#[tokio::test]
async fn health_reports_configured_stages_without_inventing_counters() {
    let state = state_with(None, 0);
    let Json(response) = health(State(state)).await;
    let health = response.data.expect("data");
    assert_eq!(health.status, "healthy");
    assert_eq!(health.worker_id, "worker-under-test");
    assert_eq!(health.components.stt.status, "ready");
    assert_eq!(
        health.components.stt.provider.as_deref(),
        Some("parakeet-tdt")
    );
    assert_eq!(health.components.stt.records_written, None);
    assert_eq!(health.components.stt.records_dropped, None);
    assert_eq!(health.components.tts.provider.as_deref(), Some("piper"));
    assert_eq!(health.components.vad.provider.as_deref(), Some("energy"));
    assert_eq!(health.components.audit.status, "not_configured");
}

#[tokio::test]
async fn the_config_endpoint_serves_the_shape_of_the_config() {
    let state = state_with(None, 0);
    let response = config(State(state)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["data"]["pipeline"]["name"], "debug-api-test");
    assert_eq!(body["data"]["stt"]["provider"], "parakeet-tdt");
}

#[tokio::test]
async fn providers_and_components_answer_before_any_provider_is_built() {
    let state = state_with(None, 0);
    let Json(providers) = providers(State(Arc::clone(&state))).await;
    let providers = providers.data.expect("data");
    assert_eq!(providers.stt.expect("stt").name, "parakeet-tdt");
    assert_eq!(providers.tts.expect("tts").name, "piper");
    assert_eq!(providers.vad.backend, "energy");

    let Json(components) = components(State(state)).await;
    assert!(components.data.expect("data").components.is_empty());
}

/// Every route the router names is mounted on a state it can serve.
#[test]
fn the_router_builds() {
    let _ = router(state_with(None, 0));
}
