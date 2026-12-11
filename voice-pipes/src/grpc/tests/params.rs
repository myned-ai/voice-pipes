use tokio_stream::wrappers::TcpListenerStream;

use super::proto::param_service_server::ParamService;
use super::*;
use crate::api::param_schema::{ParamDescriptor, ParamValueType};
use crate::api::param_store::AtomicParamStore;

fn registry() -> (Arc<ParamRegistry>, Arc<AtomicParamStore>) {
    let store = Arc::new(
        AtomicParamStore::builder()
            .float("threshold", 0.5)
            .int("min_speech_ms", 250)
            .bool("enabled", true)
            .string("voice", "alba")
            .build(),
    );
    let registry = ParamRegistry::new();
    registry.register(
        "vad",
        vec![
            ParamDescriptor::mutable_float("threshold", "Threshold", "", 0.0, 1.0),
            ParamDescriptor::mutable_int("min_speech_ms", "Min speech", "", 0, 5_000),
            ParamDescriptor::mutable_bool("enabled", "Enabled", ""),
            ParamDescriptor::mutable_str("voice", "Voice", ""),
        ],
        Arc::clone(&store) as Arc<dyn MutableParamStore>,
    );
    (Arc::new(registry), store)
}

fn update(
    component: &str,
    key: &str,
    value: Option<proto::ParamValue>,
) -> Request<proto::UpdateParamsRequest> {
    Request::new(proto::UpdateParamsRequest {
        component_id: component.to_string(),
        key: key.to_string(),
        value,
    })
}

fn float(v: f64) -> proto::ParamValue {
    param_value_to_proto(&ParamValue::Float(v))
}

// ── Conversions ─────────────────────────────────────────────

#[test]
fn every_value_kind_survives_the_wire() {
    for value in [
        ParamValue::Float(0.25),
        ParamValue::Int(-7),
        ParamValue::Bool(true),
        ParamValue::Str("alba".to_string()),
    ] {
        let back = proto_to_param_value(&param_value_to_proto(&value)).expect("a kind");
        assert_eq!(param_value_to_json(&back), param_value_to_json(&value));
    }
}

#[test]
fn a_value_without_a_kind_is_an_invalid_argument() {
    let status = proto_to_param_value(&proto::ParamValue { kind: None }).expect_err("no kind");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

#[test]
fn every_parameter_error_has_a_status_code() {
    let cases = [
        (
            ParamError::UnknownComponent("x".into()),
            tonic::Code::NotFound,
        ),
        (ParamError::UnknownKey("x".into()), tonic::Code::NotFound),
        (ParamError::Immutable, tonic::Code::InvalidArgument),
        (
            ParamError::TypeMismatch {
                expected: ParamValueType::Float,
                got: "string",
            },
            tonic::Code::InvalidArgument,
        ),
        (
            ParamError::OutOfRange {
                value: 2.0,
                min: Some(0.0),
                max: Some(1.0),
            },
            tonic::Code::InvalidArgument,
        ),
        (
            ParamError::NotInOptions(vec!["a".into()]),
            tonic::Code::InvalidArgument,
        ),
        (ParamError::Remote("gone".into()), tonic::Code::Internal),
    ];
    for (error, expected) in cases {
        let shown = error.to_string();
        let status = param_error_to_status(error);
        assert_eq!(status.code(), expected, "{shown}");
        assert_eq!(status.message(), shown);
    }
}

// ── Server ──────────────────────────────────────────────────

#[tokio::test]
async fn an_update_reaches_the_store_and_echoes_what_was_stored() {
    let (registry, store) = registry();
    let service = ParamServiceImpl::new(registry);

    let applied = service
        .update_params(update("vad", "threshold", Some(float(0.8))))
        .await
        .expect("applied")
        .into_inner()
        .applied
        .expect("the applied value");
    assert_eq!(applied.kind, Some(proto::param_value::Kind::FloatVal(0.8)));
    assert_eq!(store.float("threshold"), Some(0.8));

    let voice = Some(param_value_to_proto(&ParamValue::Str("bella".into())));
    service
        .update_params(update("vad", "voice", voice))
        .await
        .expect("applied");
    assert_eq!(
        store.string("voice").as_deref().map(String::as_str),
        Some("bella")
    );
}

/// A request the schema refuses is refused with the code that says whose
/// mistake it was, and the stored value does not move.
#[tokio::test]
async fn a_refused_update_leaves_the_store_alone() {
    let (registry, store) = registry();
    let service = ParamServiceImpl::new(registry);
    let text = |s: &str| Some(param_value_to_proto(&ParamValue::Str(s.to_string())));
    let cases = [
        ("vad", "threshold", None, tonic::Code::InvalidArgument),
        (
            "vad",
            "threshold",
            Some(proto::ParamValue { kind: None }),
            tonic::Code::InvalidArgument,
        ),
        ("nope", "threshold", Some(float(0.8)), tonic::Code::NotFound),
        ("vad", "nope", Some(float(0.8)), tonic::Code::NotFound),
        ("", "", Some(float(0.8)), tonic::Code::NotFound),
        (
            "vad",
            "threshold",
            Some(float(1.5)),
            tonic::Code::InvalidArgument,
        ),
        (
            "vad",
            "threshold",
            Some(float(-0.5)),
            tonic::Code::InvalidArgument,
        ),
        (
            "vad",
            "threshold",
            Some(float(f64::NAN)),
            tonic::Code::InvalidArgument,
        ),
        (
            "vad",
            "threshold",
            Some(float(f64::INFINITY)),
            tonic::Code::InvalidArgument,
        ),
        (
            "vad",
            "threshold",
            text("high"),
            tonic::Code::InvalidArgument,
        ),
        (
            "vad",
            "min_speech_ms",
            text("250"),
            tonic::Code::InvalidArgument,
        ),
    ];
    for (component, key, value, expected) in cases {
        let shown = format!("{component}.{key} = {value:?}");
        let status = service
            .update_params(update(component, key, value))
            .await
            .expect_err(&shown);
        assert_eq!(status.code(), expected, "{shown}");
    }
    assert_eq!(store.float("threshold"), Some(0.5));
    assert_eq!(store.int("min_speech_ms"), Some(250));
}

// ── Client ──────────────────────────────────────────────────

async fn served(registry: Arc<ParamRegistry>) -> RemoteParamStore {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(ParamServiceServer::new(ParamServiceImpl::new(registry)))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    RemoteParamStore::connect(&endpoint, "vad")
        .await
        .expect("connect")
}

#[tokio::test]
async fn the_remote_store_sets_a_parameter_in_the_other_process() {
    let (registry, store) = registry();
    let remote = served(registry).await;

    let applied = remote
        .set_param("threshold", ParamValue::Float(0.9))
        .await
        .expect("applied");
    assert!(matches!(applied, ParamValue::Float(v) if (v - 0.9).abs() < 1e-9));
    assert_eq!(store.float("threshold"), Some(0.9));

    let applied = remote
        .set_param("enabled", ParamValue::Bool(false))
        .await
        .expect("applied");
    assert!(matches!(applied, ParamValue::Bool(false)));
    assert_eq!(store.bool("enabled"), Some(false));
}

/// The far side's refusal comes back as a remote error carrying its
/// reason, not as a success and not as a panic.
#[tokio::test]
async fn the_remote_store_reports_a_refusal_as_a_remote_error() {
    let (registry, store) = registry();
    let remote = served(registry).await;

    let error = remote
        .set_param("threshold", ParamValue::Float(4.0))
        .await
        .expect_err("out of range");
    let ParamError::Remote(message) = error else {
        panic!("expected a remote error, got {error:?}");
    };
    assert!(message.contains("out of range"), "{message}");
    assert_eq!(store.float("threshold"), Some(0.5));

    let error = remote
        .set_param("nope", ParamValue::Float(0.1))
        .await
        .expect_err("unknown key");
    assert!(matches!(error, ParamError::Remote(_)), "{error:?}");
}

#[tokio::test]
async fn the_remote_store_shows_where_it_points_and_not_its_channel() {
    let channel = Channel::from_static("http://127.0.0.1:1").connect_lazy();
    let remote = RemoteParamStore::from_channel(channel, "http://127.0.0.1:1", "tts");
    let shown = format!("{remote:?}");
    assert!(
        shown.contains("tts") && shown.contains("http://127.0.0.1:1"),
        "{shown}"
    );
    assert!(remote.as_any().is::<RemoteParamStore>());
}

// ── Schema mapping (component servers) ──────────────────────

#[cfg(feature = "component-server")]
#[test]
fn a_descriptor_keeps_its_type_bounds_and_condition_on_the_wire() {
    use crate::api::param_schema::{OnlyWhen, ParamConstraints};

    let float = param_descriptor_to_proto(&ParamDescriptor::mutable_float(
        "threshold",
        "Threshold",
        "How sure",
        0.0,
        1.0,
    ));
    assert_eq!(
        (float.key.as_str(), float.value_type.as_str()),
        ("threshold", "float")
    );
    assert!(float.mutable);
    let bounds = float.constraints.expect("bounds");
    assert_eq!((bounds.min, bounds.max), (Some(0.0), Some(1.0)));
    assert!(bounds.options.is_empty());

    let choice = param_descriptor_to_proto(
        &ParamDescriptor::new("mode", "Mode", "", ParamValueType::Enum)
            .with_constraints(Some(
                ParamConstraints::default().with_options(Some(vec!["a".into(), "b".into()])),
            ))
            .with_only_when(Some(OnlyWhen::new(
                "provider".to_string(),
                vec!["x".to_string()],
            ))),
    );
    assert_eq!(choice.value_type, "enum");
    assert_eq!(choice.constraints.expect("options").options, ["a", "b"]);
    let only_when = choice.only_when.expect("condition");
    assert_eq!(
        (only_when.field.as_str(), only_when.values),
        ("provider", vec!["x".to_string()])
    );

    for (value_type, name) in [
        (ParamValueType::Int, "int"),
        (ParamValueType::Bool, "bool"),
        (ParamValueType::Path, "path"),
        (ParamValueType::Str, "str"),
    ] {
        let d = param_descriptor_to_proto(&ParamDescriptor::new("k", "K", "", value_type));
        assert_eq!(d.value_type, name);
    }
}

/// Strings go out bare; everything else as its JSON text, so a number is
/// never quoted and a string never double-quoted.
#[cfg(feature = "component-server")]
#[test]
fn current_values_go_out_as_plain_text() {
    let values = serde_json::json!({
        "voice": "alba",
        "speed": 1.25,
        "steps": 4,
        "enabled": true,
        "missing": null,
        "nested": { "a": [1, 2] },
    });
    let map = map_current_values_to_metadata(values.as_object().expect("an object"));
    assert_eq!(map.get("voice").map(String::as_str), Some("alba"));
    assert_eq!(map.get("speed").map(String::as_str), Some("1.25"));
    assert_eq!(map.get("steps").map(String::as_str), Some("4"));
    assert_eq!(map.get("enabled").map(String::as_str), Some("true"));
    assert_eq!(map.get("missing").map(String::as_str), Some("null"));
    assert_eq!(map.get("nested").map(String::as_str), Some("{\"a\":[1,2]}"));
}
