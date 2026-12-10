use super::*;

#[test]
fn a_later_client_report_replaces_an_earlier_one_but_nothing_better() {
    // First report of the turn.
    assert!(client_speech_end_may_anchor(None));
    // The speaker paused, was reported, and carried on: the second report
    // is the real end and must win.
    assert!(client_speech_end_may_anchor(Some(
        AnchorSource::ClientSpeechEnd
    )));
    // Anything from the provider or the vp observer outranks the client.
    for better in [
        AnchorSource::ProviderSpeechStopped,
        AnchorSource::VpVad,
        AnchorSource::InputTranscriptProxy,
    ] {
        assert!(
            !client_speech_end_may_anchor(Some(better)),
            "{better:?} must not be displaced by a client report"
        );
    }
}
