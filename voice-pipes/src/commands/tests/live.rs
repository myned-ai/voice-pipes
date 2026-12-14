use super::heard_text;
use crate::pipeline::AudioLedger;

#[test]
fn an_interrupted_reply_is_cut_to_what_left_the_speaker() {
    let mut ledger = AudioLedger::default();
    for (i, text) in ["First sentence.", "Second one."].iter().enumerate() {
        ledger.push((*text).to_string(), None, 0, i as u32, 24_000, 24_000, None);
    }
    assert_eq!(heard_text(&ledger, 12_000, 24_000), "First");
    assert_eq!(heard_text(&ledger, 24_000, 24_000), "First sentence.");
    assert_eq!(
        heard_text(&ledger, 48_000, 24_000),
        "First sentence. Second one."
    );
    assert_eq!(heard_text(&ledger, 0, 24_000), "");
    assert_eq!(heard_text(&ledger, 0, 0), "", "no audio was fed");
}
