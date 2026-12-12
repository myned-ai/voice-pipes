use super::*;

#[test]
fn test_perturb_prompt_determinism() {
    let adv = AcousticAdversary::new(AdversaryConfig {
        hesitation_rate: 0.8,
        self_correction_rate: 0.2,
        attempt_barge_in: false,
        barge_in_delay_ms: 400,
    });

    let text = "transfer 100 dollars to checking";
    let out1 = adv.perturb_prompt(text, 42);
    let out2 = adv.perturb_prompt(text, 42);
    assert_eq!(out1, out2);
}

#[test]
fn test_make_self_correction() {
    let adv = AcousticAdversary::default();
    let s = adv.make_self_correction("send", "$100", "$250");
    assert!(s.contains("send $100... wait, actually make that $250, not $100"));
}
