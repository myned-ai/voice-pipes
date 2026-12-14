use super::*;

fn always(hesitation_rate: f32, self_correction_rate: f32) -> DisfluencyAdversary {
    DisfluencyAdversary::new(AdversaryConfig {
        hesitation_rate,
        self_correction_rate,
        attempt_barge_in: false,
        barge_in_delay_ms: 400,
    })
}

#[test]
fn the_same_seed_gives_the_same_text() {
    let adv = always(0.8, 0.5);
    let text = "transfer 100 dollars to checking";
    assert_eq!(adv.perturb_prompt(text, 42), adv.perturb_prompt(text, 42));
}

#[test]
fn zero_rates_leave_the_text_alone() {
    let adv = always(0.0, 0.0);
    for seed in 0..50 {
        assert_eq!(
            adv.perturb_prompt("transfer 250 dollars to savings", seed),
            "transfer 250 dollars to savings"
        );
    }
}

#[test]
fn a_hesitation_is_a_filler_in_front_of_the_words() {
    let adv = always(1.0, 0.0);
    let out = adv.perturb_prompt("transfer 250 dollars", 7);
    assert!(
        out == "um, transfer 250 dollars" || out == "uh, transfer 250 dollars",
        "{out}"
    );
}

#[test]
fn a_self_correction_says_a_wrong_number_first_and_the_right_one_last() {
    let adv = always(0.0, 1.0);
    let out = adv.perturb_prompt("transfer 250 dollars from checking to savings", 3);
    assert_eq!(
        out,
        "transfer 240... wait, actually make that 250 dollars from checking to savings"
    );
    // The intended value is the last number spoken, so the goal is unchanged.
    assert!(out.rfind("250").unwrap() > out.find("240").unwrap());
}

#[test]
fn a_self_correction_needs_a_number() {
    let adv = always(0.0, 1.0);
    assert_eq!(
        adv.perturb_prompt("lock my card please", 3),
        "lock my card please"
    );
}

#[test]
fn both_perturbations_compose() {
    let adv = always(1.0, 1.0);
    let out = adv.perturb_prompt("send 20 dollars", 11);
    assert!(
        out.ends_with("send 10... wait, actually make that 20 dollars"),
        "{out}"
    );
    assert!(out.starts_with("um, ") || out.starts_with("uh, "), "{out}");
}

#[test]
fn the_decoy_is_never_the_value() {
    for v in [0, 1, 9, 19, 20, 25, 100, 250, 999] {
        assert_ne!(decoy_for(v), v);
    }
    assert_eq!(decoy_for(250), 240);
    assert_eq!(decoy_for(100), 90);
    assert_eq!(decoy_for(5), 6);
}

#[test]
fn make_self_correction_spells_out_the_repair() {
    let adv = DisfluencyAdversary::default();
    let s = adv.make_self_correction("send", "$100", "$250");
    assert!(s.contains("send $100... wait, actually make that $250, not $100"));
}
