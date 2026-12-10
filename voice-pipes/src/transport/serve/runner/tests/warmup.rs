use super::*;
use crate::component::ComponentKind;
use crate::component::test_support::{CoreBacked, comp};

/// The component as a provider hands it over.
fn marked(component: &Arc<CoreBacked>) -> Arc<dyn Component> {
    Arc::clone(component) as Arc<dyn Component>
}

fn reporter() -> (Reporter, mpsc::Receiver<ServerMessage>) {
    let (out_tx, out_rx) = mpsc::channel(8);
    let reporter = Reporter {
        session_id: "sess".into(),
        out_tx,
        audit: None,
    };
    (reporter, out_rx)
}

/// A warm-up that fails marks the component unhealthy and warns the client
/// at once, naming the provider and the stage it belongs to.
#[tokio::test]
async fn a_failed_warm_up_marks_the_component_and_warns_the_client() {
    for (stage, code, error_component, noun) in [
        (
            Stage::STT,
            ErrorCode::SttWarmupFailed,
            ErrorComponent::Stt,
            "STT provider",
        ),
        (
            Stage::TTS,
            ErrorCode::TtsWarmupFailed,
            ErrorComponent::Tts,
            "TTS provider",
        ),
        (
            Stage::LLM,
            ErrorCode::LlmWarmupFailed,
            ErrorComponent::Llm,
            "text processor",
        ),
    ] {
        let (reporter, mut out_rx) = reporter();
        let component = comp("backend", ComponentKind::Tts);
        reporter
            .finished(
                &stage,
                "acme",
                Instant::now(),
                Err::<(), _>("connection refused"),
                Some(marked(&component)),
            )
            .await;

        let health = component.0.health();
        assert_eq!(health.state, HealthState::Unhealthy);
        assert_eq!(health.reason, "warm-up failed: connection refused");

        let Some(ServerMessage::Control(ServerControl::Error {
            code: got_code,
            message,
            severity,
            turn_id,
            component: got_component,
        })) = out_rx.try_recv().ok()
        else {
            panic!("{noun}: the client was not warned");
        };
        assert_eq!(got_code, code);
        assert_eq!(got_component, Some(error_component));
        assert_eq!(severity, ErrorSeverity::Warning);
        assert_eq!(turn_id, None);
        assert_eq!(
            message,
            format!("{noun} 'acme' is unavailable: connection refused")
        );
    }
}

/// A warm-up that succeeds says nothing to the client. It clears an
/// unhealthy mark a failed warm-up left, and leaves a degraded one alone:
/// that one belongs to the auto-degrader.
#[tokio::test]
async fn a_successful_warm_up_clears_unhealthy_and_nothing_else() {
    let (reporter, mut out_rx) = reporter();

    let recovered = comp("recovered", ComponentKind::Stt);
    recovered.0.mark_unhealthy("warm-up failed: earlier");
    let degraded = comp("degraded", ComponentKind::Stt);
    degraded.0.mark_degraded("slow");

    for component in [&recovered, &degraded] {
        reporter
            .finished(
                &Stage::STT,
                "acme",
                Instant::now(),
                Ok::<(), String>(()),
                Some(marked(component)),
            )
            .await;
    }
    // A provider with no component to mark is fine too.
    reporter
        .finished(
            &Stage::STT,
            "acme",
            Instant::now(),
            Ok::<(), String>(()),
            None,
        )
        .await;

    assert_eq!(recovered.0.health().state, HealthState::Healthy);
    assert_eq!(degraded.0.health().state, HealthState::Degraded);
    assert!(out_rx.try_recv().is_err(), "a success warned the client");
}

/// A client that has already gone does not stop the outcome being recorded.
#[tokio::test]
async fn a_failure_is_still_marked_when_the_client_has_gone() {
    let (reporter, out_rx) = reporter();
    drop(out_rx);
    let component = comp("backend", ComponentKind::Tts);
    reporter
        .finished(
            &Stage::TTS,
            "acme",
            Instant::now(),
            Err::<(), _>("down"),
            Some(marked(&component)),
        )
        .await;
    assert_eq!(component.0.health().state, HealthState::Unhealthy);
}
